// Offscreen captures of a picked grid column and of the header menu, rendered through GPUI's headless renderer with
// the real text system (no desktop session needed). Dev-only:
//
//   TABLEX_CAPTURE_DIR=/abs/dir cargo test -p tablex-gpui --features bench,ui-scenarios \
//     capture_column_menu_screens -- --ignored --nocapture --test-threads=1

#[test]
#[ignore = "writes PNGs to TABLEX_CAPTURE_DIR"]
fn capture_column_menu_screens() {
    let Ok(dir) = std::env::var("TABLEX_CAPTURE_DIR") else {
        eprintln!("skipped: set TABLEX_CAPTURE_DIR to an absolute directory");
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).unwrap();
    for (theme_name, mode) in [("dark", gpui_component::ThemeMode::Dark), ("light", gpui_component::ThemeMode::Light)] {
        capture_column_menu(&dir, theme_name, mode);
    }
}

struct ColumnCapture {
    cx: gpui::HeadlessAppContext,
    handle: gpui::AnyWindowHandle,
    app: gpui::Entity<AppRoot>,
}

impl ColumnCapture {
    fn settle(&mut self) {
        for _ in 0..30 {
            self.cx.run_until_parked();
            self.cx.update_window(self.handle, |_, window, _| window.refresh()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
    }

    fn with_app<R>(&mut self, f: impl FnOnce(&mut AppRoot, &mut gpui::Window, &mut gpui::Context<AppRoot>) -> R) -> R {
        let app = self.app.clone();
        self.cx.update_window(self.handle, |_, window, app_cx| app.update(app_cx, |this, cx| f(this, window, cx))).expect("the window is open")
    }

    /// The center of header `column` of the active tab, in window points: the grid's scroll area starts at the header row.
    fn header_center(&mut self, column: usize) -> gpui::Point<gpui::Pixels> {
        self.with_app(|this, _, _| {
            let view = this.av();
            let bounds = view.grid_horizontal_scroll.bounds();
            let layout = &view.grid_ui.layout;
            gpui::point(
                bounds.left() + px(layout.gutter_width + layout.offset(column) + layout.widths[column] / 2.0 - 30.0),
                bounds.top() + px(theme::RESULT_GRID_HEADER_HEIGHT / 2.0),
            )
        })
    }

    fn mouse(&mut self, at: gpui::Point<gpui::Pixels>, button: gpui::MouseButton, modifiers: gpui::Modifiers) {
        self.cx
            .update_window(self.handle, |_, window, app| {
                window.dispatch_event(
                    gpui::PlatformInput::MouseDown(gpui::MouseDownEvent { position: at, modifiers, button, click_count: 1, first_mouse: false }),
                    app,
                );
                window.dispatch_event(gpui::PlatformInput::MouseUp(gpui::MouseUpEvent { position: at, modifiers, button, click_count: 1 }), app);
            })
            .unwrap();
        self.settle();
    }

    fn key(&mut self, key: &str) {
        let os = self.cx.update(|app| app.platform_info().os);
        let keystroke = gpui::Keystroke::parse_with_os(key, os).expect("a keystroke");
        self.cx.update_window(self.handle, |_, window, app| window.dispatch_keystroke(keystroke, app)).unwrap();
        self.settle();
    }

    fn shot(&mut self, dir: &std::path::Path, name: &str, theme_name: &str) {
        let image = self.cx.capture_screenshot(self.handle).expect("the headless renderer draws the window");
        let path = dir.join(format!("{name}-{theme_name}.png"));
        image.save(&path).expect("write the PNG");
        eprintln!("wrote {}", path.display());
    }
}

fn capture_column_menu(dir: &std::path::Path, theme_name: &str, mode: gpui_component::ThemeMode) {
    let mut cx = gpui::HeadlessAppContext::with_platform(
        // macOS builds it before `main` (see `MAIN_THREAD_TEXT_SYSTEM`); Linux has no such constraint.
        MAIN_THREAD_TEXT_SYSTEM.get().cloned().unwrap_or_else(gpui_platform::bench_text_system),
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
        .open_window(gpui::size(gpui::px(1280.0), gpui::px(820.0)), |window, cx| {
            // The UI fixture, never the user's own connections.
            let mut scenario = UiScenario::from_args(["tablex-gpui", "--ui-scenario", "connection-tree", "--ui-fixture", "sample"]).unwrap().unwrap();
            // The fixture answers at once, so the tree opens as fast as the capture clicks it.
            scenario.delay = std::time::Duration::ZERO;
            scenario.timeout_delay = std::time::Duration::ZERO;
            let view = cx.new(|cx| AppRoot::new_for_scenario(scenario, cx));
            cx.new(|cx| gpui_component::Root::new(view, window, cx))
        })
        .expect("the capture window opens");
    let handle: gpui::AnyWindowHandle = window.into();
    let root = window.entity(&cx).expect("root");
    let app = cx.update(|app| root.read(app).view().clone().downcast::<AppRoot>().expect("AppRoot"));
    let mut capture = ColumnCapture { cx, handle, app };
    capture.settle();
    // The fixture's orders table, as a click on the navigator opens it.
    for label in ["Postgres fixture", "warehouse", "public", "Tables"] {
        capture.with_app(|this, _, cx| {
            let row = this.navigator.visible_rows().into_iter().find(|row| row.label == label).expect("fixture navigator row");
            this.handle_navigator_disclosure(&row, cx);
        });
        capture.settle();
    }
    capture.with_app(|this, _, cx| {
        let row = this.navigator.visible_rows().into_iter().find(|row| row.label == "orders").expect("the orders row");
        this.handle_navigator_open(&row, cx);
    });
    capture.settle();

    // One column picked.
    let at = capture.header_center(2);
    capture.mouse(at, gpui::MouseButton::Left, Default::default());
    capture.shot(dir, "column-selected", theme_name);

    // Two ranges picked (Shift, then Cmd), the menu on one of them.
    let at = capture.header_center(3);
    capture.mouse(at, gpui::MouseButton::Left, gpui::Modifiers::shift());
    let at = capture.header_center(5);
    let secondary = capture.cx.update(|app| gpui::Modifiers::secondary_key(app));
    capture.mouse(at, gpui::MouseButton::Left, secondary);
    capture.shot(dir, "columns-selected", theme_name);
    let at = capture.header_center(3);
    capture.mouse(at, gpui::MouseButton::Right, Default::default());
    capture.shot(dir, "column-menu", theme_name);

    // The Highlight submenu: the fifth entry of a menu with the count entries.
    for _ in 0..5 {
        capture.key("down");
    }
    capture.key("right");
    capture.shot(dir, "column-menu-highlight", theme_name);
    capture.key("escape");
    capture.key("escape");
}
