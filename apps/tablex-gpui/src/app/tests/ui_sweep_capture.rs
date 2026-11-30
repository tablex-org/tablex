// Offscreen visual sweep: every UI scenario (and the capture seeds of the connection tree, Redis, Mongo and
// so on), plus a few scripted interactions, rendered through GPUI's headless Metal renderer with the real
// text system. No desktop session is needed, so it works while the Mac is locked. Dev-only:
//
//   scripts/ui-sweep.sh                       (sets the features and limits, prints the index.html path)
//
// or by hand:
//
//   TABLEX_CAPTURE_DIR=/abs/dir cargo test -p tablex-gpui --features bench,ui-scenarios \
//     capture_ui_sweep -- --ignored --nocapture --test-threads=1
//
// Environment:
//   TABLEX_CAPTURE_DIR      absolute output directory (the test is skipped when unset)
//   TABLEX_SWEEP_FILTER     comma list of names, substring match (`history,find-data`)
//   TABLEX_SWEEP_THEMES     `dark,light` (default)
//   TABLEX_SWEEP_FIXTURES   unset: each scenario's default fixture (`sample`); `all`: also populated,
//                           pending-edits, empty, loading, error, narrow, disconnected and states (a failure
//                           on one of those is a warning: not every fixture suits every scenario)
//   TABLEX_SWEEP_SIZES      `1360x860` (default); `1360x860,1000x700,800x600`
//   TABLEX_SWEEP_LOCALE     `en` (default) or `vi`: the language of the whole sweep
//
// Files: `<name>[-<fixture>]-<theme>[-<w>x<h>].png` (full resolution) and `...-small.png` (at most 1500 px
// wide), `index.html`, a contact sheet of the small ones, and `summary.txt`, each job with its PNGs (to split a
// review). A fresh app and window per capture. The test
// binary runs on a temporary data dir (see `test_data.rs`), so the user's connections, history and settings
// are never read or written; scenarios use the fixture service, never the Keychain.
//
// The scripted interactions call the methods behind the app's actions and type text into the focused input (the
// headless context cannot read an element's bounds, so there are no mouse clicks).

// `Duration` and `Instant` come from the `bench_context` module's imports (grid_bench_context.rs).
use std::panic::{catch_unwind, AssertUnwindSafe};

/// Rounds of "run tasks, move the clock, redraw" before a screenshot; the clock moves 25 ms a round (600 ms in
/// all), so the scenarios' timers (100 to 500 ms) fire and the fixtures' 700 ms loading delay does not.
const SWEEP_SETTLE_ROUNDS: usize = 24;
const SWEEP_CLOCK_STEP: Duration = Duration::from_millis(25);

/// A capture in progress: the app in its headless window, and where its PNGs go.
struct SweepCapture {
    cx: gpui::HeadlessAppContext,
    handle: gpui::AnyWindowHandle,
    app: gpui::Entity<AppRoot>,
    dir: std::path::PathBuf,
    /// The job's name, the base of its files.
    name: String,
    /// `dark` or `light`.
    theme: &'static str,
    /// `-<w>x<h>` when the sweep runs more than one size, else empty.
    size_tag: String,
    files: Vec<String>,
}

/// Opens the window of a scenario the way the capture tests do: production theme, assets and key bindings,
/// the UI fixture (never the user's data). The one place of this setup for the sweep.
fn open_sweep_app(
    scenario_args: [&str; 4],
    mode: gpui_component::ThemeMode,
    (width, height): (u32, u32),
) -> Result<(gpui::HeadlessAppContext, gpui::AnyWindowHandle, gpui::Entity<AppRoot>), String> {
    let scenario = UiScenario::from_args(["tablex-gpui", scenario_args[0], scenario_args[1], scenario_args[2], scenario_args[3]])?
        .ok_or("no scenario")?;
    let mut cx = gpui::HeadlessAppContext::with_platform(
        MAIN_THREAD_TEXT_SYSTEM.get().ok_or("no text system")?.clone(),
        Arc::new(crate::assets::Assets),
        gpui_platform::current_headless_renderer,
    );
    cx.allow_parking();
    cx.update(|app| {
        gpui_component::init(app);
        theme::init(app);
        theme::apply(mode, app);
        actions::bind_keys(app);
        app.set_reduce_motion(true);
    });
    let window = cx
        .open_window(gpui::size(gpui::px(width as f32), gpui::px(height as f32)), |window, cx| {
            let view = cx.new(|cx| AppRoot::new_for_scenario(scenario.clone(), cx));
            let root = cx.new(|cx| gpui_component::Root::new(view.clone(), window, cx));
            // What the app does after the first frame (opens a dialog or a tab, ...).
            crate::app::shell::seed_scenario_window(&view, Some(&scenario), window);
            root
        })
        .map_err(|error| format!("the window does not open: {error}"))?;
    let handle: gpui::AnyWindowHandle = window.into();
    let root = window.entity(&cx).map_err(|error| error.to_string())?;
    let app = cx.update(|app| root.read(app).view().clone().downcast::<AppRoot>().expect("AppRoot"));
    Ok((cx, handle, app))
}

impl SweepCapture {
    /// Runs the app's tasks and redraws every window (the second windows of a panel too) until it is still.
    fn settle(&mut self) {
        for _ in 0..SWEEP_SETTLE_ROUNDS {
            self.cx.advance_clock(SWEEP_CLOCK_STEP);
            self.cx.run_until_parked();
            for window in self.cx.update(|app| app.windows()) {
                // Tests have no frame loop: the callbacks of `on_next_frame` (what seeds several scenarios) run here.
                let _ = self.cx.update_window(window, |_, window, app| {
                    window.simulate_next_frame(app);
                    window.refresh();
                });
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// `f` on the app, inside its window.
    fn with_app<R>(
        &mut self,
        f: impl FnOnce(&mut AppRoot, &mut gpui::Window, &mut gpui::Context<AppRoot>) -> R,
    ) -> R {
        let app = self.app.clone();
        self.cx
            .update_window(self.handle, |_, window, app_cx| app.update(app_cx, |this, cx| f(this, window, cx)))
            .expect("the window is open")
    }

    /// `f` on the Data Compare tab, inside its window. Not through `with_app`: the tab reads the app (its `access`), which
    /// must not be mid-update.
    fn data_compare_view(&mut self, f: impl FnOnce(&mut crate::app::data_compare::DataCompareView, &mut gpui::Window, &mut gpui::Context<crate::app::data_compare::DataCompareView>)) {
        let view = self.with_app(|this, _, _| this.data_compares.values().next().cloned().expect("a Data Compare tab"));
        self.cx.update_window(self.handle, |_, window, app| view.update(app, |view, cx| f(view, window, cx))).expect("the window is open");
    }

    /// Types `text` into what has the focus, a character at a time.
    fn type_text(&mut self, text: &str) {
        let os = self.cx.update(|app| app.platform_info().os);
        for character in text.chars() {
            let keystroke = gpui::Keystroke::parse_with_os(&character.to_string(), os).expect("a keystroke");
            self.cx.update_window(self.handle, |_, window, app| window.dispatch_keystroke(keystroke, app)).unwrap();
        }
        self.settle();
    }

    /// Writes `window` as `<base>-<theme>[<size>].png` and its `-small.png`.
    fn shot(&mut self, base: &str, window: gpui::AnyWindowHandle) -> Result<(), String> {
        let image = self.cx.capture_screenshot(window).map_err(|error| format!("{base}: no screenshot: {error}"))?;
        let stem = format!("{base}-{}{}", self.theme, self.size_tag);
        image.save(self.dir.join(format!("{stem}.png"))).map_err(|error| format!("{stem}: {error}"))?;
        let small = if image.width() > 1500 {
            let height = (u64::from(image.height()) * 1500 / u64::from(image.width())).max(1) as u32;
            image::imageops::resize(&image, 1500, height, image::imageops::FilterType::CatmullRom)
        } else {
            image
        };
        small.save(self.dir.join(format!("{stem}-small.png"))).map_err(|error| format!("{stem}: {error}"))?;
        self.files.push(stem);
        Ok(())
    }

    /// The app's window as `<base>`, any other (a panel's window of its own) as `<base>-window2`, ...
    fn shot_all(&mut self, base: &str) -> Result<(), String> {
        self.shot(base, self.handle)?;
        let others: Vec<_> = self.cx.update(|app| app.windows()).into_iter().filter(|window| *window != self.handle).collect();
        for (index, window) in others.into_iter().enumerate() {
            self.shot(&format!("{base}-window{}", index + 2), window)?;
        }
        Ok(())
    }
}

type SweepScript = fn(&mut SweepCapture) -> Result<(), String>;

/// One thing to render: a scenario and fixture (plus capture seeds), and optionally what to do in it first.
struct SweepJob {
    name: String,
    scenario: &'static str,
    fixture: &'static str,
    /// Capture seeds (`TABLEX_SEED_*`), set for this capture only.
    seeds: &'static [(&'static str, &'static str)],
    script: Option<SweepScript>,
    /// Whether a render error fails the test (the default fixture of a scenario) or is a warning.
    required: bool,
}

/// Scenario variants that the scenario flags alone do not reach: the capture seeds the binary reads.
const SWEEP_SEEDS: &[(&str, &str, &[(&str, &str)])] = &[
    ("connection-tree-colors", "connection-tree", &[("TABLEX_SEED_CONNECTION_TREE", "1")]),
    ("schema-compare", "connection-tree", &[("TABLEX_SEED_SCHEMA_COMPARE", "1")]),
    ("find-data", "connection-tree", &[("TABLEX_SEED_FIND_DATA", "1")]),
    ("access-notice", "assistant", &[("TABLEX_SEED_ACCESS_NOTICE", "1")]),
    ("mongo-aggregate-text", "mongo-grid", &[("TABLEX_SEED_AGGREGATE", "text")]),
    ("mongo-aggregate-stages", "mongo-grid", &[("TABLEX_SEED_AGGREGATE", "stages")]),
    ("mongo-aggregate-write", "mongo-grid", &[("TABLEX_SEED_AGGREGATE", "write")]),
    ("mongo-script", "mongo-grid", &[("TABLEX_SEED_SCRIPT", "1")]),
    ("redis-hash", "redis", &[("TABLEX_SEED_REDIS", "hash")]),
    ("redis-string", "redis", &[("TABLEX_SEED_REDIS", "string")]),
    ("redis-console", "redis", &[("TABLEX_SEED_REDIS", "console")]),
    ("redis-confirm", "redis", &[("TABLEX_SEED_REDIS", "confirm")]),
    ("properties-review", "table-properties-edit", &[("TABLEX_SEED_PROPERTIES", "review")]),
    ("properties-type", "table-properties-edit", &[("TABLEX_SEED_PROPERTIES", "type")]),
    ("properties-indexes", "table-properties-edit", &[("TABLEX_SEED_PROPERTIES", "indexes")]),
    ("properties-foreign-keys", "table-properties-edit", &[("TABLEX_SEED_PROPERTIES", "foreign-keys")]),
    ("diagram-draft", "table-diagram", &[("TABLEX_SEED_DIAGRAM", "draft")]),
    ("diagram-legacy", "database-diagram", &[("TABLEX_SEED_DIAGRAM", "legacy")]),
    ("tls-postgres", "new-connection", &[("TABLEX_SEED_TLS", "postgres")]),
    ("tls-mysql", "new-connection", &[("TABLEX_SEED_TLS", "mysql")]),
    ("tls-mongodb", "new-connection", &[("TABLEX_SEED_TLS", "mongodb")]),
    ("tls-postgres-error", "new-connection", &[("TABLEX_SEED_TLS", "postgres-error")]),
    ("tunnel-test", "new-connection", &[("TABLEX_SEED_TUNNEL", "test")]),
    ("tunnel-chain", "new-connection", &[("TABLEX_SEED_TUNNEL", "test,chain")]),
    ("missing-driver-asking", "missing-driver", &[("TABLEX_SEED_MISSING_DRIVER", "postgresql,asking")]),
    ("missing-driver-connecting", "missing-driver", &[("TABLEX_SEED_MISSING_DRIVER", "postgresql,connecting")]),
    ("driver-manager-extra", "driver-manager", &[("TABLEX_SEED_EXTRA_DRIVERS", "1")]),
    ("shell-addon-installed", "driver-manager", &[("TABLEX_SEED_SHELL_ADDON", "installed")]),
    ("shell-addon-update", "driver-manager", &[("TABLEX_SEED_SHELL_ADDON", "update")]),
    ("shell-addon-needs-driver", "driver-manager", &[("TABLEX_SEED_SHELL_ADDON", "needs-driver")]),
    ("dm-all-tool-update", "driver-manager", &[("TABLEX_SEED_TOOL_UPDATE", "1")]),
    ("dm-all-search-tool", "driver-manager", &[("TABLEX_SEED_TOOL_UPDATE", "1"), ("TABLEX_SEED_DM_QUERY", "mcp")]),
    ("dm-updates-tool-update", "driver-manager", &[("TABLEX_SEED_TOOL_UPDATE", "1"), ("TABLEX_SEED_DM_FILTER", "updates")]),
    ("dm-tools-tool-update", "driver-manager", &[("TABLEX_SEED_TOOL_UPDATE", "1"), ("TABLEX_SEED_DM_FILTER", "tools")]),
    ("updates-install-available", "updates", &[("TABLEX_SEED_UPDATE", "available")]),
    ("updates-install-downloading", "updates", &[("TABLEX_SEED_UPDATE", "downloading")]),
    ("updates-install-ready", "updates", &[("TABLEX_SEED_UPDATE", "ready")]),
    ("updates-install-ready-toast", "updates", &[("TABLEX_SEED_UPDATE", "toast")]),
];

/// The scripted interactions: the cases that broke lately. `(name, scenario, fixture, script)`.
const SWEEP_SCRIPTS: &[(&str, &str, &str, SweepScript)] = &[
    ("value-panel-right", "result-grid", "populated", |c| sweep_value_panel(c, CellDetailPlacement::Right)),
    ("value-panel-bottom", "result-grid", "populated", |c| sweep_value_panel(c, CellDetailPlacement::Bottom)),
    ("value-panel-popup", "result-grid", "populated", |c| sweep_value_panel(c, CellDetailPlacement::Popup)),
    ("value-panel-window", "result-grid", "populated", |c| sweep_value_panel(c, CellDetailPlacement::Window)),
    ("value-panel-convert", "mongo-grid", "populated", sweep_value_panel_convert),
    ("history-place-right", "query-history", "sample", |c| sweep_history_place(c, crate::settings::HistoryDetailPlace::Right)),
    ("history-place-bottom", "query-history", "sample", |c| sweep_history_place(c, crate::settings::HistoryDetailPlace::Bottom)),
    ("history-place-popup", "query-history", "sample", |c| sweep_history_place(c, crate::settings::HistoryDetailPlace::Popup)),
    ("history-place-window", "query-history", "sample", |c| sweep_history_place(c, crate::settings::HistoryDetailPlace::Window)),
    ("error-log-bottom", "result-grid", "populated", |c| sweep_error_log(c, crate::settings::ErrorLogPlace::Bottom)),
    ("error-log-right", "result-grid", "populated", |c| sweep_error_log(c, crate::settings::ErrorLogPlace::Right)),
    ("error-log-popup", "result-grid", "populated", |c| sweep_error_log(c, crate::settings::ErrorLogPlace::Popup)),
    ("command-palette-cai-dat", "showcase", "showcase", sweep_palette_cai_dat),
    ("sidebar-active-only", "connection-tree", "states", sweep_sidebar_active_only),
    ("mongo-view-switch", "mongo-grid", "sample", sweep_mongo_view_switch),
    ("grid-hscroll-mongo", "mongo-grid", "populated", sweep_grid_hscroll),
    ("grid-hscroll-sql", "result-grid", "populated", sweep_grid_hscroll),
    ("grid-pinned-hscroll-resize", "result-grid", "populated", sweep_grid_pinned_resize),
    ("data-compare", "connection-tree", "sample", |c| sweep_data_compare(c, true)),
    ("data-compare-options", "connection-tree", "sample", |c| sweep_data_compare(c, false)),
];

/// What a capture seed does in its window before the shot, if anything.
fn sweep_seed_script(name: &str) -> Option<SweepScript> {
    name.starts_with("shell-addon").then_some(sweep_shell_addon as SweepScript)
}

/// The MongoDB Shell add-on is a row under MongoDB in the driver list (the Tools tab lists the free-standing tools
/// only): show the NoSQL drivers so MongoDB and its add-on are in view, with MongoDB's queued update dropped.
fn sweep_shell_addon(c: &mut SweepCapture) -> Result<(), String> {
    c.with_app(|this, _, cx| {
        this.driver_ui.queue.cancel("mongodb");
        this.driver_ui.model.set_filter(driver_manager::DriverFilter::Category(engine_driver_host::DriverCategory::Nosql));
        cx.notify();
    });
    c.settle();
    let name = c.name.clone();
    c.shot_all(&name)
}

fn sweep_value_panel(c: &mut SweepCapture, placement: CellDetailPlacement) -> Result<(), String> {
    c.with_app(|this, _, cx| {
        let tab = this.active_id();
        this.select_grid_cell(tab, crate::grid::CellPosition { row: 1, column: 1 });
        this.open_cell_detail_tab(tab, CellDetailTab::Details, cx);
        this.set_cell_detail_placement(tab, placement, cx);
    });
    c.settle();
    let name = c.name.clone();
    c.shot_all(&name)
}

/// A date cell offers the convert-preview menu: the value header then holds the label, the menu and
/// the edit/copy buttons, here in the narrowest side panel.
fn sweep_value_panel_convert(c: &mut SweepCapture) -> Result<(), String> {
    c.settle();
    let found = c.with_app(|this, _, cx| {
        let tab = this.active_id();
        // The resizable layout reads the width when it first renders: set it before opening.
        if let Some(runtime) = this.workspace.active_tab().map(|tab| tab.id).and_then(|id| this.workspace.runtime_mut(id)) {
            runtime.cell_detail.right_width = 240.0;
        }
        this.select_grid_cell(tab, crate::grid::CellPosition { row: 0, column: 0 });
        this.open_cell_detail_tab(tab, CellDetailTab::Details, cx);
        this.set_cell_detail_placement(tab, CellDetailPlacement::Right, cx);
        (0..24).any(|column| {
            this.select_grid_cell(tab, crate::grid::CellPosition { row: 0, column });
            this.refresh_cell_detail(tab);
            this.selected_cell_detail(tab)
                .is_some_and(|detail| !crate::cell_value::convert_options(&detail.value).is_empty())
        })
    });
    if !found {
        return Err("no cell with convert options in the first row".into());
    }
    c.settle();
    let name = c.name.clone();
    c.shot_all(&name)
}

fn sweep_history_place(c: &mut SweepCapture, place: crate::settings::HistoryDetailPlace) -> Result<(), String> {
    c.settle(); // the scenario opens the tab and selects the failed run after 500 ms
    c.with_app(|this, _, cx| this.set_history_place(place, cx));
    c.settle();
    let name = c.name.clone();
    let shot = c.shot_all(&name);
    // The place is a setting: put it back for the captures after this one.
    c.with_app(|this, _, cx| this.set_history_place(crate::settings::HistoryDetailPlace::Right, cx));
    shot
}

fn sweep_error_log(c: &mut SweepCapture, place: crate::settings::ErrorLogPlace) -> Result<(), String> {
    c.with_app(|this, window, cx| {
        this.report_error(Area::Query, None, "relation \"orders_archive\" does not exist");
        this.report_warning(Area::Navigator, None, "Could not refresh the schema list: connection reset by peer");
        this.report_error(Area::Connect, None, "connection refused (os error 61)");
        this.report_error(Area::Export, None, "No space left on device while writing export.csv");
        let mut next = (**this.settings).clone();
        next.appearance.set_error_log(place);
        this.apply_settings(next, None, cx);
        this.open_error_log(None, window, cx);
    });
    c.settle();
    let name = c.name.clone();
    let shot = c.shot_all(&name);
    c.with_app(|this, _, cx| {
        let mut next = (**this.settings).clone();
        next.appearance.set_error_log(crate::settings::ErrorLogPlace::Bottom);
        this.apply_settings(next, None, cx);
    });
    shot
}

/// Cmd+K, then "cai dat" (the Vietnamese UI, where the palette's diacritic-free match is for).
fn sweep_palette_cai_dat(c: &mut SweepCapture) -> Result<(), String> {
    let before = crate::i18n::current();
    crate::i18n::set(crate::i18n::Locale::Vi);
    c.settle();
    // Cmd+K runs this (`OpenCommandPalette`); the typed text then goes to the palette's own input.
    c.with_app(|this, window, cx| this.toggle_command_palette(window, cx));
    c.settle();
    c.type_text("cai dat");
    let name = c.name.clone();
    let shot = c.shot_all(&name);
    crate::i18n::set(before);
    shot
}

fn sweep_sidebar_active_only(c: &mut SweepCapture) -> Result<(), String> {
    let name = c.name.clone();
    c.settle();
    c.shot(&format!("{name}-off"), c.handle)?;
    c.with_app(|this, _, cx| {
        let mut options = this.navigator.search_options().clone();
        options.connected_only = true;
        this.update_sidebar_search(options, cx);
    });
    c.settle();
    c.shot(&format!("{name}-on"), c.handle)
}

/// The table scrolled sideways: at rest, a part of the way across a column, in the middle and at the far
/// right. The header cells must sit over their body cells and the row-number header over the row numbers.
fn sweep_grid_hscroll(c: &mut SweepCapture) -> Result<(), String> {
    let name = c.name.clone();
    c.settle();
    for (tag, share) in [("left", 0.0), ("partial", 0.07), ("middle", 0.5), ("right", 1.0)] {
        c.with_app(|this, _, cx| {
            let scroll = this.av().grid_horizontal_scroll.clone();
            let x = (f32::from(scroll.max_offset().x) * share).round();
            scroll.set_offset(gpui::point(gpui::px(-x), scroll.offset().y));
            cx.notify();
        });
        c.settle();
        c.shot(&format!("{name}-{tag}"), c.handle)?;
    }
    Ok(())
}

/// A pinned column and the grid scrolled so the next column sits partly under the sticky row-number and pinned block, as is
/// and after the window got wider: the header cells stay over their body cells and the hidden part starts at the block's edge.
fn sweep_grid_pinned_resize(c: &mut SweepCapture) -> Result<(), String> {
    let name = c.name.clone();
    c.settle();
    c.with_app(|this, _, cx| {
        let tab = this.active_id();
        this.pin_column(tab, 0, cx);
        let layout = &mut this.av_mut().grid_ui.layout;
        for column in 0..layout.widths.len() {
            layout.set_width(column, [96.0, 160.0, 224.0, 128.0, 288.0][column % 5]);
        }
        cx.notify();
    });
    c.settle();
    let scrolled = c.with_app(|this, _, cx| {
        let scroll = this.av().grid_horizontal_scroll.clone();
        scroll.set_offset(gpui::point(gpui::px(-70.0), scroll.offset().y));
        cx.notify();
        f32::from(scroll.max_offset().x) > 70.0
    });
    if !scrolled {
        return Err("the grid does not scroll sideways".into());
    }
    c.settle();
    c.shot(&format!("{name}-as-is"), c.handle)?;
    let size = c.with_app(|_, window, _| window.viewport_size());
    c.cx
        .update_window(c.handle, |_, window, app| {
            window.resize(gpui::size(size.width * 1.2, size.height));
            window.bounds_changed(app);
        })
        .map_err(|error| error.to_string())?;
    c.settle();
    c.shot(&format!("{name}-wider"), c.handle)
}

/// Runs the tasks until `done` holds for the Data Compare tab (its reads and its compare run on worker threads).
fn sweep_data_compare_wait(c: &mut SweepCapture, what: &str, done: impl Fn(&crate::app::data_compare::Snapshot) -> bool) -> Result<(), String> {
    for _ in 0..40 {
        if c.with_app(|this, _, cx| this.data_compares.values().next().is_some_and(|view| done(&view.read(cx).snapshot(cx)))) {
            return Ok(());
        }
        c.settle();
    }
    Err(format!("Data Compare: timed out waiting for {what}"))
}

/// The Data Compare tab over in-memory tables: `compared`, after a finished compare with some rows checked and the script
/// shown; else the options and the target before a run.
fn sweep_data_compare(c: &mut SweepCapture, compared: bool) -> Result<(), String> {
    let name = c.name.clone();
    c.with_app(|this, window, cx| this.open_scenario_data_compare(window, cx));
    sweep_data_compare_wait(c, "the source to be read", |snapshot| snapshot.source_ready && !snapshot.tables_loading)?;
    c.data_compare_view(|view, window, cx| view.scenario_pick_target(window, cx));
    sweep_data_compare_wait(c, "the target to be read", |snapshot| snapshot.target_ready && !snapshot.tables_loading)?;
    if !compared {
        c.data_compare_view(|view, window, cx| view.scenario_options(window, cx));
        c.settle();
        return c.shot_all(&name);
    }
    c.data_compare_view(|view, window, cx| view.scenario_compare(window, cx));
    sweep_data_compare_wait(c, "the compare to end", |snapshot| snapshot.ready)?;
    c.data_compare_view(|view, _, cx| view.scenario_script(cx));
    sweep_data_compare_wait(c, "the script to be built", |snapshot| snapshot.script.is_some())?;
    c.settle();
    c.shot_all(&name)
}

fn sweep_mongo_view_switch(c: &mut SweepCapture) -> Result<(), String> {
    let name = c.name.clone();
    c.settle();
    c.shot(&format!("{name}-table"), c.handle)?;
    c.with_app(|this, _, cx| {
        let tab = this.active_id();
        this.set_mongo_view(tab, crate::mongo_result::MongoResultView::Document, cx);
    });
    c.settle();
    c.shot(&format!("{name}-json"), c.handle)?;
    c.with_app(|this, _, cx| {
        let tab = this.active_id();
        this.toggle_mongo_document_view(tab, cx);
    });
    c.settle();
    c.shot(&format!("{name}-tree"), c.handle)
}

/// Sets environment variables for one capture and puts them back after it, panic or not.
struct SweepEnv(Vec<(&'static str, Option<std::ffi::OsString>)>);

impl SweepEnv {
    fn set(seeds: &[(&'static str, &'static str)]) -> Self {
        Self(
            seeds
                .iter()
                .map(|(key, value)| {
                    let before = std::env::var_os(key);
                    std::env::set_var(key, value);
                    (*key, before)
                })
                .collect(),
        )
    }
}

impl Drop for SweepEnv {
    fn drop(&mut self) {
        for (key, before) in self.0.drain(..) {
            match before {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

/// The sweep's language (`TABLEX_SWEEP_LOCALE`, `en` by default). A fresh app applies the language of its settings
/// (English in tests), so each capture sets this again after the app is built.
fn sweep_locale() -> crate::i18n::Locale {
    match std::env::var("TABLEX_SWEEP_LOCALE").as_deref() {
        Ok("vi") => crate::i18n::Locale::Vi,
        Ok("en") | Err(_) => crate::i18n::Locale::En,
        Ok(other) => panic!("TABLEX_SWEEP_LOCALE: unknown locale {other}"),
    }
}

fn sweep_list(name: &str, default: &str) -> Vec<String> {
    let raw = std::env::var(name).unwrap_or_else(|_| default.to_string());
    raw.split(',').map(|item| item.trim().to_string()).filter(|item| !item.is_empty()).collect()
}

fn sweep_panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|text| text.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "panic".into())
}

/// Renders one job in one theme and size in a fresh app; the stems of the PNGs it wrote.
fn sweep_run(
    job: &SweepJob,
    dir: &std::path::Path,
    (theme_name, mode): (&'static str, gpui_component::ThemeMode),
    size: (u32, u32),
    size_tag: &str,
) -> Result<Vec<String>, String> {
    let _env = SweepEnv::set(job.seeds);
    let args = ["--ui-scenario", job.scenario, "--ui-fixture", job.fixture];
    // The narrow fixture is about the small window.
    let size = if job.fixture == "narrow" {
        UiScenario::from_args(["tablex-gpui", args[0], args[1], args[2], args[3]])?.map_or(size, |scenario| scenario.window_size())
    } else {
        size
    };
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        // The OS language of a Vietnamese sweep is Vietnamese, so the fresh app starts in it and what it writes while it
        // seeds its scenario (a toast, an error card, the labels the sidebar keeps) is Vietnamese too.
        crate::i18n::set_system_language(Some(sweep_locale().code()));
        let (cx, handle, app) = open_sweep_app(args, mode, size)?;
        crate::i18n::set(sweep_locale());
        let mut capture = SweepCapture {
            cx,
            handle,
            app,
            dir: dir.to_path_buf(),
            name: job.name.clone(),
            theme: theme_name,
            size_tag: size_tag.to_string(),
            files: Vec::new(),
        };
        // What the app does when the language is switched under open views (placeholders made in English).
        if crate::i18n::current() != crate::i18n::Locale::En {
            capture.with_app(|this, window, cx| this.settings_language_changed(window, cx));
        }
        capture.settle();
        // The Updates scenarios open their dialog on an 800 ms timer (after the 600 ms the first settle moves the clock).
        if job.scenario.starts_with("updates") {
            capture.settle();
        }
        match job.script {
            Some(script) => script(&mut capture)?,
            None => {
                let name = capture.name.clone();
                capture.shot_all(&name)?
            }
        }
        Ok::<_, String>(capture.files)
    }));
    match outcome {
        Ok(result) => result,
        Err(payload) => Err(format!("panic: {}", sweep_panic_text(payload.as_ref()))),
    }
}

fn sweep_html_escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn sweep_write_index(dir: &std::path::Path, files: &[String], problems: &[String], took: Duration) {
    let mut html = String::from(
        "<!doctype html><meta charset=utf-8><title>tablex UI sweep</title>\
         <style>body{font:13px -apple-system,sans-serif;margin:16px;background:#1b1b1d;color:#ddd}\
         .grid{display:grid;grid-template-columns:repeat(auto-fill,minmax(460px,1fr));gap:14px}\
         figure{margin:0}img{width:100%;border:1px solid #444;display:block}figcaption{padding:3px 0;font-family:monospace}\
         .bad{color:#f88}a{color:inherit}</style>",
    );
    html += &format!("<h2>{} images in {:.0}s</h2>", files.len(), took.as_secs_f32());
    if !problems.is_empty() {
        html += "<h3 class=bad>Not rendered</h3><ul class=bad>";
        for problem in problems {
            html += &format!("<li>{}</li>", sweep_html_escape(problem));
        }
        html += "</ul>";
    }
    html += "<div class=grid>";
    let mut sorted = files.to_vec();
    sorted.sort();
    for stem in sorted {
        html += &format!(
            "<figure><a href=\"{stem}.png\"><img loading=lazy src=\"{stem}-small.png\"></a><figcaption>{stem}</figcaption></figure>"
        );
    }
    html += "</div>";
    std::fs::write(dir.join("index.html"), html).expect("write index.html");
}

#[test]
#[ignore = "writes PNGs to TABLEX_CAPTURE_DIR"]
fn capture_ui_sweep() {
    let Ok(dir) = std::env::var("TABLEX_CAPTURE_DIR") else {
        eprintln!("skipped: set TABLEX_CAPTURE_DIR to an absolute directory");
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    assert!(dir.is_absolute(), "TABLEX_CAPTURE_DIR must be absolute");
    std::fs::create_dir_all(&dir).unwrap();
    let started = Instant::now();

    let filter = sweep_list("TABLEX_SWEEP_FILTER", "");
    let themes: Vec<(&'static str, gpui_component::ThemeMode)> = sweep_list("TABLEX_SWEEP_THEMES", "dark,light")
        .iter()
        .map(|name| match name.as_str() {
            "dark" => ("dark", gpui_component::ThemeMode::Dark),
            "light" => ("light", gpui_component::ThemeMode::Light),
            other => panic!("TABLEX_SWEEP_THEMES: unknown theme {other}"),
        })
        .collect();
    let sizes: Vec<(u32, u32)> = sweep_list("TABLEX_SWEEP_SIZES", "1360x860")
        .iter()
        .map(|size| {
            let (width, height) = size.split_once('x').unwrap_or_else(|| panic!("TABLEX_SWEEP_SIZES: bad size {size}"));
            (width.parse().expect("a width"), height.parse().expect("a height"))
        })
        .collect();
    let all_fixtures = std::env::var("TABLEX_SWEEP_FIXTURES").as_deref() == Ok("all");
    sweep_locale();

    let mut jobs: Vec<SweepJob> = Vec::new();
    for kind in crate::ui_scenario::ScenarioKind::ALL {
        let name = kind.name();
        jobs.push(SweepJob { name: name.into(), scenario: name, fixture: "sample", seeds: &[], script: None, required: true });
        if all_fixtures && !kind.uses_showcase_data() {
            for fixture in ["populated", "pending-edits", "empty", "loading", "error", "narrow", "disconnected", "states"] {
                jobs.push(SweepJob { name: format!("{name}-{fixture}"), scenario: name, fixture, seeds: &[], script: None, required: false });
            }
        }
    }
    for (name, scenario, seeds) in SWEEP_SEEDS {
        jobs.push(SweepJob { name: (*name).into(), scenario, fixture: "sample", seeds, script: sweep_seed_script(name), required: true });
    }
    for (name, scenario, fixture, script) in SWEEP_SCRIPTS {
        jobs.push(SweepJob { name: (*name).into(), scenario, fixture, seeds: &[], script: Some(*script), required: true });
    }
    jobs.retain(|job| filter.is_empty() || filter.iter().any(|wanted| job.name.contains(wanted.as_str())));

    let (mut files, mut failures, mut warnings) = (Vec::new(), Vec::new(), Vec::new());
    // `summary.txt`: one line per job with the PNGs it wrote, so reviewers can split the work.
    let mut summary = String::new();
    for job in &jobs {
        let mut job_files: Vec<String> = Vec::new();
        let mut job_errors: Vec<String> = Vec::new();
        for theme in &themes {
            for size in &sizes {
                let size_tag = if sizes.len() > 1 { format!("-{}x{}", size.0, size.1) } else { String::new() };
                let began = Instant::now();
                match sweep_run(job, &dir, *theme, *size, &size_tag) {
                    Ok(written) => {
                        eprintln!("ok   {} {} {}x{} ({:.1}s, {} png)", job.name, theme.0, size.0, size.1, began.elapsed().as_secs_f32(), written.len());
                        job_files.extend(written.iter().cloned());
                        files.extend(written);
                    }
                    Err(error) => {
                        let line = format!("{} {} {}x{}: {error}", job.name, theme.0, size.0, size.1);
                        eprintln!("FAIL {line}");
                        job_errors.push(format!("{} {}x{}: {error}", theme.0, size.0, size.1));
                        if job.required { failures.push(line) } else { warnings.push(line) }
                    }
                }
            }
        }
        summary += &format!("{}: {}\n", job.name, job_files.iter().map(|stem| format!("{stem}.png")).collect::<Vec<_>>().join(" "));
        for error in job_errors {
            summary += &format!("  not rendered, {error}\n");
        }
    }
    std::fs::write(dir.join("summary.txt"), summary).expect("write summary.txt");
    let problems: Vec<String> = failures.iter().cloned().chain(warnings.iter().map(|line| format!("(fixture) {line}"))).collect();
    sweep_write_index(&dir, &files, &problems, started.elapsed());
    eprintln!(
        "ui-sweep: {} jobs, {} png, {} failed, {} fixture warnings, {:.0}s -> {}",
        jobs.len(),
        files.len() * 2,
        failures.len(),
        warnings.len(),
        started.elapsed().as_secs_f32(),
        dir.join("index.html").display()
    );
    assert!(failures.is_empty(), "render errors:\n{}", failures.join("\n"));
}
