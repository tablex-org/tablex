// Time zones: the cell details' "Date/time → time zone" conversion, a column's own format, the
// "Show date-times in" setting and the connection's override, each through the real controls.
//
// * The convert and settings tests use an Arrow page with PostgreSQL-shaped columns (a timestamptz
//   as the text the server prints, with the native type the driver reports).
// * The column format test runs the REAL SQLite driver behind a real host session: an integer
//   column of epochs, read back from the table's data tab.

use crate::time_zone::{Pattern, TimeFormat, Unit, Zone};

/// An Arrow page the way a PostgreSQL result carries its time columns: a bigint of epochs, text
/// that reads as a date-time, a `timestamptz` and a `timestamp` as the server prints them.
fn tz_batch() -> std::sync::Arc<arrow_array::RecordBatch> {
    use arrow_schema::{DataType, Field, Schema};
    let native = |name: &str, native: &str| {
        Field::new(name, DataType::Utf8, true).with_metadata(std::collections::HashMap::from([(
            crate::grid_arrow::NATIVE_TYPE_METADATA_KEY.to_owned(),
            native.to_owned(),
        )]))
    };
    let schema = std::sync::Arc::new(Schema::new(vec![
        Field::new("epoch", DataType::Int64, true),
        Field::new("naive", DataType::Utf8, true),
        native("stamp", "timestamp with time zone"),
        native("wall", "timestamp without time zone"),
    ]));
    let text = |values: Vec<Option<&str>>| std::sync::Arc::new(arrow_array::StringArray::from(values)) as arrow_array::ArrayRef;
    std::sync::Arc::new(
        arrow_array::RecordBatch::try_new(
            schema,
            vec![
                std::sync::Arc::new(arrow_array::Int64Array::from(vec![Some(1_752_033_379), Some(1_752_033_379_687)])) as arrow_array::ArrayRef,
                text(vec![Some("2025-07-09 03:56:19"), Some("not a date")]),
                text(vec![Some("2024-01-02 04:04:05.25+01"), None]),
                text(vec![Some("2024-01-02 04:04:05.25"), Some("2024-06-01 00:00:00")]),
            ],
        )
        .expect("a valid page"),
    )
}

/// An app with a query tab of [`tz_batch`] on the PostgreSQL fixture connection.
fn tz_app(cx: &mut TestAppContext) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext, u64) {
    cx.update(|app| {
        gpui_component::init(app);
        crate::theme::init(app);
        actions::bind_keys(app);
    });
    let (root, visual) = cx.add_window_view(|window, cx| {
        let view = cx.new(AppRoot::new_for_test);
        gpui_component::Root::new(view, window, cx)
    });
    let app = visual.cx.read(|app| root.read(app).view().clone().downcast::<AppRoot>().expect("AppRoot"));
    visual.simulate_resize(gpui::size(gpui::px(1000.0), gpui::px(900.0)));
    let tab = app.update(visual, |this, _| {
        let id = this.workspace.open_query_tab_with_metadata(
            "tz",
            TabMetadata { connection_id: crate::ui_fixture::POSTGRES_ID.to_string(), ..Default::default() },
        );
        let runtime = this.workspace.runtime_mut(id).expect("a runtime");
        // A tab that has run: its details panel shows the result.
        runtime.last_executed_query = Some(String::new());
        runtime.grid = GridState::new(GridContentSource::Arrow(ArrowGridSource::new(vec![tz_batch()])));
        this.reset_active_view();
        id
    });
    settle(visual);
    (app, visual, tab)
}

fn tz_text(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, row: usize, column: usize) -> String {
    app.read_with(visual, |this, _| this.active_grid().cell_text(CellPosition { row, column }).expect("a cell").to_string())
}

fn tz_raw(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, row: usize, column: usize) -> String {
    app.read_with(visual, |this, _| this.active_grid().full_cell_text(CellPosition { row, column }).expect("a cell"))
}

fn tz_format(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, tab: u64) -> TimeFormat {
    app.read_with(visual, |this, _| this.view(tab).detail_ui.time.as_ref().expect("the controls exist").format.borrow().clone())
}

/// Picks the zone matching `typed` from the open searchable zone list of the control `trigger`:
/// opens it with a click, types, takes the first match with the keys.
fn tz_pick_zone(visual: &mut gpui::VisualTestContext, trigger: &'static str, typed: &str) {
    click_selector(visual, trigger);
    visual.simulate_input(typed);
    settle(visual);
    visual.simulate_keystrokes("down");
    visual.simulate_keystrokes("enter");
    settle(visual);
}

#[gpui::test]
fn the_time_zone_conversion_has_real_controls_and_only_changes_the_preview(cx: &mut TestAppContext) {
    let (app, visual, tab) = tz_app(cx);
    app.update(visual, |this, cx| this.open_cell_detail_tab(this.active_id(), CellDetailTab::Details, cx));
    let open_details = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, row: usize, column: usize| {
        app.update(visual, |this, _| this.select_grid_cell(this.active_id(), CellPosition { row, column }));
        settle(visual);
    };

    // An epoch offers the conversion next to the old ones; a text that is no date offers none.
    open_details(&app, visual, 1, 1);
    assert!(visual.debug_bounds("cell-detail-convert").is_none(), "plain text has no conversion");
    open_details(&app, visual, 0, 0);
    click_selector(visual, "cell-detail-convert");
    // Original value, Unix seconds → ISO, Date/time → time zone.
    pick_header_sort_entry(visual, 3);
    assert!(visual.debug_bounds("cell-detail-time-zone").is_some(), "the preview and its controls");
    assert!(visual.debug_bounds("cell-detail-time-zone-result").is_some());
    assert!(visual.debug_bounds("cell-detail-time-unit-select").is_some(), "an integer needs its unit");
    assert!(visual.debug_bounds("cell-detail-time-read-as-select").is_none(), "an integer has no wall clock to read");
    assert!(visual.debug_bounds("cell-detail-time-target-select").is_some() && visual.debug_bounds("cell-detail-time-pattern-select").is_some());
    let format = tz_format(&app, visual, tab);
    assert_eq!((format.unit, format.target.clone(), format.pattern), (Unit::Auto, Zone::Local, Pattern::Iso), "this computer's zone first");

    // The zone: a searchable list of every IANA zone.
    tz_pick_zone(visual, "cell-detail-time-target-select", "Ho_Chi");
    assert_eq!(tz_format(&app, visual, tab).target, Zone::Named("Asia/Ho_Chi_Minh".into()));
    // The pattern: the fourth option.
    pick_with_keys(visual, "cell-detail-time-pattern-select", 3);
    assert_eq!(tz_format(&app, visual, tab).pattern, Pattern::DateTimeOffset);
    let format = tz_format(&app, visual, tab);
    let shown = crate::cell_value::time_zone_preview("1752033379", &format).unwrap();
    assert_eq!(shown.text, "2025-07-09 10:56:19+07:00");
    assert!(visual.debug_bounds("cell-detail-time-zone-result").is_some() && visual.debug_bounds("cell-detail-time-zone-error").is_none());
    // The unit: Milliseconds turns the 10 digits into 1970; the preview says so, nothing is written.
    pick_with_keys(visual, "cell-detail-time-unit-select", 2);
    assert_eq!(tz_format(&app, visual, tab).unit, Unit::Millis);
    assert_eq!(tz_raw(&app, visual, 0, 0), "1752033379", "display only: the cell is not touched");
    assert_eq!(tz_text(&app, visual, 0, 0), "1752033379");
    assert!(app.read_with(visual, |this, _| this.view(tab).detail_ui.edit.is_none()));

    // The choice is the column's and follows the selection down it: the next cell of the column that the conversion applies
    // to shows its preview without picking it again; another column has its own choice, and a cell it does not apply to
    // shows its value.
    open_details(&app, visual, 1, 0);
    assert!(visual.debug_bounds("cell-detail-time-zone-result").is_some(), "still on for the next cell of the column");
    open_details(&app, visual, 0, 1);
    assert!(visual.debug_bounds("cell-detail-time-zone").is_none(), "another column has not chosen it");
    open_details(&app, visual, 1, 1);
    assert!(visual.debug_bounds("cell-detail-time-zone").is_none(), "not a date: its value only");
    // A date-time without an offset is read in a chosen zone (and has no unit): chosen for its column.
    open_details(&app, visual, 0, 1);
    click_selector(visual, "cell-detail-convert");
    // Original value, ISO → Unix seconds, ISO → Unix milliseconds, Date/time → time zone.
    pick_header_sort_entry(visual, 4);
    assert!(visual.debug_bounds("cell-detail-time-zone-result").is_some(), "chosen for this column");
    assert!(visual.debug_bounds("cell-detail-time-read-as-select").is_some());
    assert!(visual.debug_bounds("cell-detail-time-unit-select").is_none());
    assert_eq!(tz_format(&app, visual, tab).target, Zone::Named("Asia/Ho_Chi_Minh".into()), "the controls keep what was chosen");
    tz_pick_zone(visual, "cell-detail-time-read-as-select", "New_York");
    assert_eq!(tz_format(&app, visual, tab).read_as, Zone::Named("America/New_York".into()));
}

#[gpui::test]
fn show_date_times_in_moves_instants_only_and_a_connection_can_override_it(cx: &mut TestAppContext) {
    let (app, visual, _tab) = tz_app(cx);
    let (epoch, naive, stamp, wall) = (0, 1, 2, 3);
    // As the database returns them (the default): nothing changes.
    assert_eq!(tz_text(&app, visual, 0, stamp), "2024-01-02 04:04:05.25+01");
    // A moved column names its zone under its name, so the display is not taken for the stored value.
    let marks = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext| {
        settle(visual);
        let painted: Vec<bool> = (0..4).map(|column| visual.debug_bounds(leak(format!("grid-header-zone-{column}"))).is_some()).collect();
        let state = app.read_with(visual, |this, _| {
            this.view(this.active_id()).grid_ui.zone_marks.as_ref().and_then(|marks| marks.get(2).cloned().flatten())
        });
        (painted, state)
    };
    assert_eq!(marks(&app, visual), (vec![false; 4], None), "nothing moved, nothing named");

    let set = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, zone: &str, pattern: crate::settings::DateTimePattern| {
        app.update(visual, |this, cx| {
            let mut settings = (**this.settings).clone();
            settings.results.datetime_zone = zone.into();
            settings.results.set_datetime_pattern(pattern);
            this.apply_settings(settings, None, cx);
        });
        settle(visual);
    };
    set(&app, visual, "UTC", crate::settings::DateTimePattern::Source);
    assert_eq!(tz_text(&app, visual, 0, stamp), "2024-01-02 03:04:05.25+00:00", "an instant moves to UTC");
    assert_eq!(tz_text(&app, visual, 0, wall), "2024-01-02 04:04:05.25", "a value without a zone is never moved");
    let utc = crate::app::column_time::ZoneMark { zone: "UTC".into(), source: crate::app::column_time::ZoneSource::Settings };
    assert_eq!(marks(&app, visual), (vec![false, false, true, false], Some(utc.clone())), "only the instant column is named");
    assert!(utc.tooltip().contains("Settings"), "the tooltip says where to change it: {}", utc.tooltip());
    assert_eq!((tz_text(&app, visual, 0, epoch).as_str(), tz_text(&app, visual, 0, naive).as_str()), ("1752033379", "2025-07-09 03:56:19"), "integers and text are not date-time columns");
    assert_eq!(tz_raw(&app, visual, 0, stamp), "2024-01-02 04:04:05.25+01", "copy, edit and export read the stored text");
    assert!(app.read_with(visual, |this, _| this.active_grid().cell_is_null(CellPosition { row: 1, column: stamp })), "NULL stays NULL");

    // The pattern with the offset; it also rewrites a value without a zone (no offset is invented).
    set(&app, visual, "UTC", crate::settings::DateTimePattern::WithOffset);
    assert_eq!(tz_text(&app, visual, 0, stamp), "2024-01-02 03:04:05+00:00");
    assert_eq!(tz_text(&app, visual, 0, wall), "2024-01-02 04:04:05");
    set(&app, visual, "", crate::settings::DateTimePattern::IsoMillis);
    assert_eq!(tz_text(&app, visual, 0, stamp), "2024-01-02 04:04:05.250", "the zone stays the value's own");
    assert_eq!(marks(&app, visual), (vec![false; 4], None), "a pattern alone moves no zone");
    assert_eq!(tz_text(&app, visual, 1, wall), "2024-06-01 00:00:00.000");

    // The connection's own zone wins; "Use global" gives the global one back.
    set(&app, visual, "UTC", crate::settings::DateTimePattern::Source);
    let tokyo = with_override(ConnectionProfile::default(), "results.datetime_zone", OverrideValue::Text("Asia/Tokyo".into()));
    give_profile(&app, visual, crate::ui_fixture::POSTGRES_ID, tokyo);
    app.update(visual, |this, cx| this.refresh_time_displays(cx));
    assert_eq!(tz_text(&app, visual, 0, stamp), "2024-01-02 12:04:05.25+09:00");
    let tokyo = crate::app::column_time::ZoneMark { zone: "Asia/Tokyo".into(), source: crate::app::column_time::ZoneSource::Connection };
    assert_eq!(marks(&app, visual).1, Some(tokyo), "the connection's zone, named as its own");
    give_profile(&app, visual, crate::ui_fixture::POSTGRES_ID, ConnectionProfile::default());
    app.update(visual, |this, cx| this.refresh_time_displays(cx));
    assert_eq!(tz_text(&app, visual, 0, stamp), "2024-01-02 03:04:05.25+00:00");
}

#[gpui::test]
fn the_value_pane_shows_a_moved_date_time_as_the_grid_does_and_names_the_stored_one(cx: &mut TestAppContext) {
    let (app, visual, tab) = tz_app(cx);
    let (stamp, wall) = (2, 3);
    app.update(visual, |this, cx| this.open_cell_detail_tab(this.active_id(), CellDetailTab::Details, cx));
    let select = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, column: usize| {
        app.update(visual, |this, _| this.select_grid_cell(this.active_id(), CellPosition { row: 0, column }));
        settle(visual);
    };
    let shown = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext| {
        settle(visual);
        let detail = app.read_with(visual, |this, _| {
            let detail = this.workspace.runtime(tab).and_then(|runtime| runtime.cell_detail.detail.clone()).expect("the pane has a cell");
            (detail.value.to_string(), detail.shown_in.map(|shown| (shown.text, shown.zone)))
        });
        (detail, visual.debug_bounds("cell-detail-shown-in").is_some())
    };
    select(&app, visual, stamp);
    let stored = "2024-01-02 04:04:05.25+01".to_owned();
    assert_eq!(shown(&app, visual), ((stored.clone(), None), false), "as the database returns it: nothing to say");

    // The setting changes while the pane is open: it follows at once, and says what is stored.
    app.update(visual, |this, cx| {
        let mut settings = (**this.settings).clone();
        settings.results.datetime_zone = "UTC".into();
        this.apply_settings(settings, None, cx);
    });
    let moved = Some(("2024-01-02 03:04:05.25+00:00".to_owned(), "UTC".to_owned()));
    assert_eq!(shown(&app, visual), ((stored.clone(), moved.clone()), true), "the grid's text, the stored one named");
    // A value without a zone is not moved, and the next date-time shows it again.
    select(&app, visual, wall);
    assert_eq!(shown(&app, visual).0 .1, None);
    assert!(!shown(&app, visual).1);
    select(&app, visual, stamp);
    assert_eq!(shown(&app, visual), ((stored.clone(), moved), true));

    // Back to the stored text when the setting is cleared.
    app.update(visual, |this, cx| {
        let mut settings = (**this.settings).clone();
        settings.results.datetime_zone = String::new();
        this.apply_settings(settings, None, cx);
    });
    assert_eq!(shown(&app, visual), ((stored, None), false));
}

#[gpui::test]
fn the_settings_page_picks_the_zone_and_the_pattern_with_its_own_controls(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = settings_app(cx);
    open_settings_page(&app, visual);
    settings_nav(visual, "results");
    assert!(rendered(visual, "setting-control-results.datetime_zone".into()), "Show date-times in");
    assert!(rendered(visual, "setting-control-results.datetime_format".into()));
    // The zone: "As the database returns them" first; typing finds a zone; the pick lands in the draft.
    assert_eq!(draft_of(&app, visual).results.datetime_zone, "");
    tz_pick_zone(visual, "setting-control-results.datetime_zone", "Tokyo");
    assert_eq!(draft_of(&app, visual).results.datetime_zone, "Asia/Tokyo");
    // The pattern with the offset is the fourth option; the file keeps `datetime_format` readable by an older release.
    pick_with_keys(visual, "setting-control-results.datetime_format", 3);
    let draft = draft_of(&app, visual);
    assert_eq!(draft.results.datetime_pattern(), crate::settings::DateTimePattern::WithOffset);
    let json = serde_json::to_value(&draft).unwrap();
    assert_eq!((json["results"]["datetime_format"].as_str(), json["results"]["datetime_offset"].as_bool()), (Some("source"), Some(true)));
    assert_eq!(json["results"]["datetime_zone"], "Asia/Tokyo");
}

#[test]
fn an_older_release_reads_the_settings_and_a_newer_one_is_tolerated() {
    use crate::settings::{DateTimeFormat, DateTimePattern, Settings};
    // Defaults write none of the new keys: a file nobody touched is what 0.1.15 wrote.
    let json = serde_json::to_value(Settings::default()).unwrap();
    assert!(json["results"].get("datetime_offset").is_none());
    assert_eq!((json["results"]["datetime_zone"].as_str(), json["results"]["datetime_format"].as_str()), (Some(""), Some("source")));
    // A file from before the keys existed.
    let old: Settings = serde_json::from_str(r#"{"results":{"datetime_format":"iso_millis","page_size":50}}"#).unwrap();
    assert_eq!(old.results.datetime_pattern(), DateTimePattern::IsoMillis);
    assert_eq!(old.results.datetime_zone, "");
    // A file with keys this release does not know (a later one wrote it) is read, the known ones used.
    let newer: Settings = serde_json::from_str(r#"{"results":{"datetime_zone":"UTC","datetime_offset":true,"datetime_future":{"a":1}}}"#).unwrap();
    assert_eq!((newer.results.datetime_zone.as_str(), newer.results.datetime_pattern()), ("UTC", DateTimePattern::WithOffset));
    // With offset keeps the old key at a value an older release knows.
    let mut written = Settings::default();
    written.results.set_datetime_pattern(DateTimePattern::WithOffset);
    assert_eq!(written.results.datetime_format, DateTimeFormat::Source);
    written.results.set_datetime_pattern(DateTimePattern::Iso);
    assert!(!written.results.datetime_offset);
    // The connection's own key is one more override: an older release skips what it does not list.
    let overrides = engine_connect::profile::Overrides::from_json(r#"{"results.datetime_zone":"Asia/Tokyo","connection.session_time_zone":"+07:00","x.future":true}"#);
    assert_eq!(overrides.session_time_zone().as_deref(), Some("+07:00"));
    assert!(overrides.to_json().contains("results.datetime_zone"));
}

const TZ_SEED: &str = "CREATE TABLE events(id INTEGER PRIMARY KEY, at INTEGER, label TEXT); \
     INSERT INTO events(at, label) VALUES (1752033379, 'a'), (1752033379687, 'b'), (NULL, 'c');";

fn tz_header_menu(rig: &mut SqlRig<'_>, column: usize) {
    let header = rig.visual.debug_bounds(leak(format!("grid-header-cell-{column}"))).expect("the header is painted");
    rig.visual.simulate_event(gpui::MouseDownEvent { button: MouseButton::Right, position: header.center(), modifiers: Default::default(), click_count: 1, first_mouse: false });
    settle(rig.visual);
}

#[gpui::test]
fn a_columns_own_format_shows_an_epoch_column_as_date_times_without_touching_the_values(cx: &mut TestAppContext) {
    let db = SqliteDb::new(TZ_SEED);
    let mut rig = oa_rig(cx, &db);
    oa_open_table_tab(&mut rig, "events");
    wait_until(rig.visual, "the grid header", |visual| visual.debug_bounds("grid-header-cell-1").is_some());
    let (app, connection) = (rig.app.clone(), rig.key.clone());
    // The table's data tab (the rig's own query tab is another one).
    let tab = app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().id);
    let at = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, row: usize| {
        app.read_with(visual, |this, _| {
            let id = this.workspace.active_tab().unwrap().id;
            let grid = this.grid(id);
            (grid.cell_text(CellPosition { row, column: 1 }).map(|text| text.to_string()), grid.full_cell_text(CellPosition { row, column: 1 }))
        })
    };

    // The header menu offers "Show as Date-Time…" on the integer column and nothing on the text one.
    tz_header_menu(&mut rig, 1);
    assert!(rig.visual.debug_bounds("header-menu-time-format").is_some(), "the integer column offers it");
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    tz_header_menu(&mut rig, 2);
    assert!(rig.visual.debug_bounds("header-menu-time-format").is_none(), "a text column does not");
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);

    // The dialog: unit, zone and pattern for an integer (no zone to read a wall clock in).
    tz_header_menu(&mut rig, 1);
    let entry = rig.visual.debug_bounds("header-menu-time-format").unwrap();
    rig.visual.simulate_click(entry.center(), Default::default());
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("column-time-dialog").is_some());
    assert!(rig.visual.debug_bounds("column-time-unit-select").is_some() && rig.visual.debug_bounds("column-time-read-as-select").is_none());
    assert!(rig.visual.debug_bounds("column-time-clear").is_none(), "nothing to clear yet");
    assert!(rig.visual.debug_bounds("column-time-example").is_some(), "the first value, as the choices show it");
    tz_pick_zone(rig.visual, "column-time-target-select", "Tokyo");
    pick_with_keys(rig.visual, "column-time-pattern-select", 1);
    click_selector(rig.visual, "column-time-apply");
    assert!(rig.visual.debug_bounds("column-time-dialog").is_none(), "Apply closes the dialog");

    // Both epochs (10 and 13 digits) read through Auto; the stored numbers stay.
    assert_eq!(at(&app, rig.visual, 0), (Some("2025-07-09 12:56:19".into()), Some("1752033379".into())));
    assert_eq!(at(&app, rig.visual, 1), (Some("2025-07-09 12:56:19".into()), Some("1752033379687".into())));
    assert!(app.read_with(rig.visual, |this, _| this.active_grid().cell_is_null(CellPosition { row: 2, column: 1 })));
    assert!(rig.visual.debug_bounds("grid-body-cell-0-1").is_some());
    assert!(rig.visual.debug_bounds("grid-header-zone-1").is_some(), "the header names the zone of the column's format");
    // Saved per connection, database, schema, table and column.
    let (stored_connection, key) = app.read_with(rig.visual, |this, _| this.column_key(tab, 1).expect("a table column"));
    assert_eq!((stored_connection.as_str(), key.table.as_str(), key.column.as_str()), (connection.as_str(), "events", "at"));
    let expected = TimeFormat { unit: Unit::Auto, read_as: Zone::Utc, target: Zone::Named("Asia/Tokyo".into()), pattern: Pattern::DateTime };
    wait_until(rig.visual, "the format is saved", |_| {
        crate::app::column_time::ColumnTimeDoc::load(&engine_storage::app_db::default_path(), &connection).find(&key) == Some(&expected)
    });

    // A reload of the page (another run of the table) keeps the format; the menu now has Clear format.
    // With "Size columns from their values" on (off by default), so the fit below is measured.
    app.update(rig.visual, |this, _| {
        this.grid_display.auto_size_columns = true;
        this.reset_tab_view(tab);
    });
    assert_eq!(at(&app, rig.visual, 0).0.as_deref(), Some("2025-07-09 12:56:19"));
    // The column is fitted to the date-time it shows (19 characters), not to the stored 10 or 13 digits.
    let (width, wanted) = app.read_with(rig.visual, |this, _| {
        let layout = &this.view(tab).grid_ui.layout;
        (layout.widths[1], (19.0 * this.grid_display.font_size * 0.6 + 18.0).clamp(layout.min_width, layout.max_width))
    });
    assert!((width - wanted).abs() < 0.01, "width {width}, wanted {wanted}");
    app.update(rig.visual, |this, _| {
        this.grid_display.auto_size_columns = false;
        this.reset_tab_view(tab);
    });
    settle(rig.visual);
    tz_header_menu(&mut rig, 1);
    let entry = rig.visual.debug_bounds("header-menu-time-format").unwrap();
    rig.visual.simulate_click(entry.center(), Default::default());
    settle(rig.visual);
    click_selector(rig.visual, "column-time-clear");
    assert_eq!(at(&app, rig.visual, 0).0.as_deref(), Some("1752033379"), "cleared: the stored value again");
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("grid-header-zone-1").is_none(), "and no zone in the header");
    wait_until(rig.visual, "the format is cleared", |_| {
        crate::app::column_time::ColumnTimeDoc::load(&engine_storage::app_db::default_path(), &connection).find(&key).is_none()
    });
}

#[gpui::test]
fn selection_stats_run_on_the_stored_numbers_of_an_epoch_column_shown_as_dates(cx: &mut TestAppContext) {
    let (app, visual, tab) = tz_app(cx);
    app.update(visual, |this, _| {
        let format = TimeFormat { unit: Unit::Auto, target: Zone::Utc, pattern: Pattern::DateTime, ..TimeFormat::default() };
        let columns = crate::time_zone::TimeColumns::new(vec![Some(format.resolve().unwrap()), None, None, None]);
        this.grid(tab).source().set_time_columns(Some(std::sync::Arc::new(columns)));
    });
    assert_eq!(tz_text(&app, visual, 0, 0), "2025-07-09 03:56:19", "the epoch column shows dates");
    // Sum / Avg run on the stored numbers, as copy does.
    let label = app.update(visual, |this, _| {
        let selection = this.av().grid_ui.selection.clone();
        let mut selection = selection.borrow_mut();
        selection.select(CellPosition { row: 0, column: 0 });
        selection.extend_to(CellPosition { row: 1, column: 0 });
        drop(selection);
        this.selection_stats(tab).expect("stats").sums_label().unwrap_or_default()
    });
    assert!(label.contains("SUM: 1753785413066"), "{label}");
}

#[gpui::test]
fn a_column_format_reads_a_value_without_an_offset_in_the_connections_session_zone(cx: &mut TestAppContext) {
    use engine_connect::profile::{OverrideValue, SESSION_TIME_ZONE};
    let (app, visual, _tab) = tz_app(cx);
    let id = crate::ui_fixture::POSTGRES_ID;
    let set = |visual: &mut gpui::VisualTestContext, text: Option<&str>| {
        app.update(visual, |this, _| {
            let mut profile = crate::settings::connection::ConnectionProfile::default();
            if let Some(text) = text {
                profile.overrides.set(SESSION_TIME_ZONE, OverrideValue::Text(text.into()));
            }
            this.connection_policy.set_profile(id, profile);
        });
    };
    let read_as = |visual: &mut gpui::VisualTestContext| app.read_with(visual, |this, _| this.default_read_as(id));
    assert_eq!(read_as(visual), Zone::Utc, "no session zone: UTC");
    set(visual, Some("Asia/Tokyo"));
    assert_eq!(read_as(visual), Zone::Named("Asia/Tokyo".into()));
    set(visual, Some("UTC"));
    assert_eq!(read_as(visual), Zone::Utc);
    // An offset is a zone of its own.
    set(visual, Some("+07:00"));
    assert_eq!(read_as(visual), Zone::Named("+07:00".into()));
    // A zone this build does not know by name (an alias of the server's) stays UTC.
    for unknown in ["Mars/Olympus", "local"] {
        set(visual, Some(unknown));
        assert_eq!(read_as(visual), Zone::Utc, "{unknown}");
    }
    // Without one, the zone the server said its session runs in (MySQL and MariaDB).
    set(visual, None);
    app.update(visual, |this, _| this.driver_runtime.session_zones.insert(id.into(), Zone::Named("-05:00".into())));
    assert_eq!(read_as(visual), Zone::Named("-05:00".into()));
    // After a `SET time_zone` the server's answer wins over what the connection asked for.
    set(visual, Some("Asia/Tokyo"));
    assert_eq!(read_as(visual), Zone::Named("-05:00".into()));
}

#[gpui::test]
fn a_zone_that_lands_is_kept_for_the_session_it_was_asked_of_and_dropped_for_one_that_is_gone(cx: &mut TestAppContext) {
    let db = SqliteDb::new(ITEMS_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    let (app, tab, key, session) = (rig.app.clone(), rig.tab, rig.key.clone(), rig.session.clone());
    let zone = |name: &str| Some(Zone::Named(name.into()));
    let of = |rig: &SqlRig<'_>| rig.app.read_with(rig.visual, |this, _| this.session_zone_of(tab, &key).cloned());
    let land = |rig: &mut SqlRig<'_>, answer: Option<Zone>, at_connect: bool| {
        let (key, session) = (rig.key.clone(), session.clone());
        rig.app.update(rig.visual, |this, cx| this.session_zone_detected(&key, &session, answer, at_connect, cx));
    };
    // Right after the connect: the shared session's zone, and the one a new session starts in.
    land(&mut rig, zone("+07:00"), true);
    assert_eq!(of(&rig), zone("+07:00"));
    assert_eq!(app.read_with(rig.visual, |this, _| this.driver_runtime.connect_zones.get(&key).cloned()), zone("+07:00"));
    // After a `SET time_zone` of the shared session: the connection's zone moves, the one new sessions start in does not.
    land(&mut rig, zone("-05:00"), false);
    assert_eq!(of(&rig), zone("-05:00"));
    assert_eq!(app.read_with(rig.visual, |this, _| this.driver_runtime.connect_zones.get(&key).cloned()), zone("+07:00"));
    // The server not saying which zone: none is assumed.
    land(&mut rig, None, false);
    assert_eq!(of(&rig), None);
    land(&mut rig, zone("+01:00"), false);
    // The session went away (a disconnect, or a reconnect that registered another): its answer is not kept.
    app.update(rig.visual, |this, _| this.driver_runtime.sessions.remove(&key));
    land(&mut rig, zone("+09:00"), true);
    assert_eq!(app.read_with(rig.visual, |this, _| this.driver_runtime.session_zones.get(&key).cloned()), zone("+01:00"));
    assert_eq!(app.read_with(rig.visual, |this, _| this.driver_runtime.connect_zones.get(&key).cloned()), zone("+07:00"));
}

#[gpui::test]
fn a_tabs_own_session_keeps_its_own_zone_and_the_shared_one_is_left_alone(cx: &mut TestAppContext) {
    let db = SqliteDb::new(ITEMS_SEED);
    let mut rig = SqlRig::sqlite(cx, &db);
    let (a, key, shared) = (rig.tab, rig.key.clone(), rig.session.clone());
    let zone = |name: &str| Some(Zone::Named(name.into()));
    let app = rig.app.clone();
    app.update(rig.visual, |this, _| {
        this.driver_runtime.connect_zones.insert(key.clone(), Zone::Named("+07:00".into()));
        // A `SET time_zone` of the shared session moved it away from the zone connections start in.
        this.driver_runtime.session_zones.insert(key.clone(), Zone::Named("-05:00".into()));
    });
    rig.click("tx-mode-manual");
    rig.run_on(a, "INSERT INTO items(name) VALUES ('own')");
    let own = app.read_with(rig.visual, |this, _| this.driver_runtime.tab_sessions.get(&a).expect("a session of its own").session.clone());
    let other = rig.second_tab();
    let of = |rig: &SqlRig<'_>, tab: u64| rig.app.read_with(rig.visual, |this, _| this.session_zone_of(tab, &key).cloned());
    // A new session starts in the zone connections start in, not in the one the shared session was set to.
    assert_eq!(of(&rig, a), zone("+07:00"));
    assert_eq!(of(&rig, other), zone("-05:00"));
    // `SET time_zone` on the tab's session: that tab reads in the new zone, the other tab (shared session) does not.
    let land = |rig: &mut SqlRig<'_>, session: &std::sync::Arc<engine_driver_host::SharedDriverSession>, answer: Option<Zone>| {
        let (key, session) = (rig.key.clone(), session.clone());
        rig.app.update(rig.visual, |this, cx| this.session_zone_detected(&key, &session, answer, false, cx));
    };
    land(&mut rig, &own, zone("Asia/Tokyo"));
    assert_eq!(of(&rig, a), zone("Asia/Tokyo"));
    assert_eq!(of(&rig, other), zone("-05:00"));
    land(&mut rig, &own, None);
    assert_eq!(of(&rig, a), None, "the server did not say: not the connection's zone");
    // `SET time_zone` on the shared session: the tab on its own session is not moved.
    land(&mut rig, &shared, zone("+01:00"));
    assert_eq!(of(&rig, other), zone("+01:00"));
    assert_eq!(of(&rig, a), None);
}
