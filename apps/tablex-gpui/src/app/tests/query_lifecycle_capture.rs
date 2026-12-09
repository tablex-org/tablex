// Offscreen captures of the result area while a query runs and after it was cancelled, through GPUI's headless
// renderer with the real text system. Dev-only:
//
//   TABLEX_CAPTURE_DIR=/abs/dir cargo test -p tablex-gpui --features bench,ui-scenarios \
//     capture_query_lifecycle -- --ignored --nocapture --test-threads=1
//
// One PNG per screen and theme: `running-<surface>` (the old rows dimmed under the layer with the time and Cancel; the
// toolbar's Run is a Cancel), `cancelled-<surface>` (the notice over the old rows), for a SQL table, a MongoDB
// collection and a Redis key.

/// `shell_capture_window` with the text system of the process when it has one (macOS builds it on the main thread), else
/// a fresh one (Linux builds it anywhere).
fn lifecycle_capture_window(
    mode: gpui_component::ThemeMode,
    scenario: UiScenario,
) -> (gpui::HeadlessAppContext, gpui::AnyWindowHandle, gpui::Entity<AppRoot>) {
    let text_system = MAIN_THREAD_TEXT_SYSTEM.get().cloned().unwrap_or_else(gpui_platform::bench_text_system);
    let mut cx = gpui::HeadlessAppContext::with_platform(
        text_system,
        Arc::new(crate::assets::Assets),
        gpui_platform::current_headless_renderer,
    );
    cx.allow_parking();
    cx.update(|app| {
        gpui_component::init(app);
        theme::init(app);
        theme::apply(mode, app);
        app.set_reduce_motion(true);
    });
    let window = cx
        .open_window(gpui::size(gpui::px(1280.0), gpui::px(800.0)), |window, cx| {
            let view = cx.new(|cx| AppRoot::new_for_scenario(scenario, cx));
            cx.new(|cx| gpui_component::Root::new(view, window, cx))
        })
        .expect("the capture window opens");
    let handle: gpui::AnyWindowHandle = window.into();
    let root = window.entity(&cx).expect("root");
    let app = cx.update(|app| root.read(app).view().clone().downcast::<AppRoot>().expect("AppRoot"));
    (cx, handle, app)
}

#[test]
#[ignore = "writes PNGs to TABLEX_CAPTURE_DIR"]
fn capture_query_lifecycle() {
    let Ok(dir) = std::env::var("TABLEX_CAPTURE_DIR") else {
        eprintln!("skipped: set TABLEX_CAPTURE_DIR to an absolute directory");
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).unwrap();
    for (theme_name, mode) in [("light", gpui_component::ThemeMode::Light), ("dark", gpui_component::ThemeMode::Dark)] {
        for (surface, scenario_kind, fixture) in [
            ("sql-table", "result-grid", "populated"),
            ("mongo", "mongo-grid", "populated"),
            ("redis", "redis", "sample"),
        ] {
            for state in ["running", "cancelled"] {
                let scenario = UiScenario::from_args(["tablex-gpui", "--ui-scenario", scenario_kind, "--ui-fixture", fixture])
                    .unwrap()
                    .unwrap();
                let (mut cx, handle, app) = lifecycle_capture_window(mode, scenario);
                shell_capture_frames(&mut cx, handle);
                cx.update_window(handle, |_, _, app_cx| {
                    app.update(app_cx, |this, cx| {
                        let tab = this.workspace.active_tab().unwrap().id;
                        let run = this.workspace.runtime_mut(tab).unwrap().query.begin().expect("a run begins");
                        if state == "running" {
                            this.query_tasks.registry.register(tab, run);
                            let started = std::time::Instant::now().checked_sub(std::time::Duration::from_secs(12)).unwrap();
                            this.query_tasks.started_at.insert(tab, (run, started));
                        } else {
                            this.workspace.runtime_mut(tab).unwrap().cancel_sql_run();
                        }
                        cx.notify();
                    });
                })
                .unwrap();
                shell_capture_frames(&mut cx, handle);
                let image = cx.capture_screenshot(handle).expect("the headless renderer draws the window");
                let path = dir.join(format!("{state}-{surface}-{theme_name}.png"));
                image.save(&path).expect("write the PNG");
                eprintln!("wrote {}", path.display());
            }
        }
    }
}
