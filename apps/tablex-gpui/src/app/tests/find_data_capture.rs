// Offscreen captures of the Find Data tab with a finished search (dark and light), rendered through GPUI's headless Metal renderer with
// the real text system. Dev-only:
//
//   TABLEX_CAPTURE_DIR=/abs/dir cargo test -p tablex-gpui --features bench,ui-scenarios \
//     capture_find_data_screens -- --ignored --nocapture --test-threads=1

#[test]
#[ignore = "writes PNGs to TABLEX_CAPTURE_DIR"]
fn capture_find_data_screens() {
    let Ok(dir) = std::env::var("TABLEX_CAPTURE_DIR") else {
        eprintln!("skipped: set TABLEX_CAPTURE_DIR to an absolute directory");
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).unwrap();
    for (theme_name, mode) in [("dark", gpui_component::ThemeMode::Dark), ("light", gpui_component::ThemeMode::Light)] {
        let mut cx = gpui::HeadlessAppContext::with_platform(
            MAIN_THREAD_TEXT_SYSTEM.get().expect("text system").clone(),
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
            .open_window(gpui::size(gpui::px(1280.0), gpui::px(760.0)), |window, cx| {
                let scenario = UiScenario::from_args(["tablex-gpui", "--ui-scenario", "connection-tree", "--ui-fixture", "sample"]).unwrap().unwrap();
                let view = cx.new(|cx| AppRoot::new_for_scenario(scenario, cx));
                cx.new(|cx| gpui_component::Root::new(view, window, cx))
            })
            .expect("the capture window opens");
        let handle: gpui::AnyWindowHandle = window.into();
        let root = window.entity(&cx).expect("root");
        let app = cx.update(|app| root.read(app).view().clone().downcast::<AppRoot>().expect("AppRoot"));
        let settle = |cx: &mut gpui::HeadlessAppContext| {
            for _ in 0..40 {
                cx.run_until_parked();
                cx.update_window(handle, |_, window, _| window.refresh()).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
        };
        settle(&mut cx);
        cx.update_window(handle, |_, window, app_cx| app.update(app_cx, |this, cx| this.open_scenario_find_data(window, cx))).unwrap();
        settle(&mut cx);
        let image = cx.capture_screenshot(handle).expect("the headless renderer draws the window");
        let path = dir.join(format!("find-data-{theme_name}.png"));
        image.save(&path).expect("write the PNG");
        eprintln!("wrote {}", path.display());
        // The table filter open, and a Copy SQL pressed.
        cx.update_window(handle, |_, _, app_cx| {
            app.update(app_cx, |this, cx| {
                let view = this.find_datas.values().next().cloned().expect("the tab");
                view.update(cx, |view, cx| view.open_tables_panel_for_test(cx));
            })
        })
        .unwrap();
        settle(&mut cx);
        let image = cx.capture_screenshot(handle).expect("the headless renderer draws the window");
        let path = dir.join(format!("find-data-tables-{theme_name}.png"));
        image.save(&path).expect("write the PNG");
        eprintln!("wrote {}", path.display());
        let shot = |cx: &mut gpui::HeadlessAppContext, name: &str| {
            let image = cx.capture_screenshot(handle).expect("the headless renderer draws the window");
            let path = dir.join(format!("find-data-{name}-{theme_name}.png"));
            image.save(&path).expect("write the PNG");
            eprintln!("wrote {}", path.display());
        };
        // A mouse click at a point (in points) of the window.
        let click = |cx: &mut gpui::HeadlessAppContext, x: f32, y: f32| {
            cx.update_window(handle, |_, window, app| {
                let position = gpui::point(gpui::px(x), gpui::px(y));
                window.dispatch_event(
                    gpui::PlatformInput::MouseDown(gpui::MouseDownEvent { position, modifiers: Default::default(), button: gpui::MouseButton::Left, click_count: 1, first_mouse: false }),
                    app,
                );
                window.dispatch_event(gpui::PlatformInput::MouseUp(gpui::MouseUpEvent { position, modifiers: Default::default(), button: gpui::MouseButton::Left, click_count: 1 }), app);
            })
            .unwrap();
            settle(cx);
        };
        // The table filter is shut again, and Copy SQL is pressed on the first table.
        cx.update_window(handle, |_, _, app_cx| {
            app.update(app_cx, |this, cx| {
                let view = this.find_datas.values().next().cloned().expect("the tab");
                view.update(cx, |view, cx| {
                    view.close_tables_panel_for_test(cx);
                    view.copy_sql(0, cx);
                });
            })
        })
        .unwrap();
        settle(&mut cx);
        shot(&mut cx, "copy-sql");
        // The mode Select open, then the schema Select open.
        for (name, x, y) in [("select-mode", 333.0, 172.0), ("select-schema", 911.0, 172.0)] {
            click(&mut cx, x, y);
            shot(&mut cx, name);
            // A click outside closes it.
            click(&mut cx, 900.0, 700.0);
        }
        // A Production connection asks before it is searched.
        cx.update_window(handle, |_, window, app_cx| {
            app.update(app_cx, |this, _| {
                this.connection_policy.set_profile(
                    crate::ui_fixture::POSTGRES_ID,
                    engine_connect::profile::ConnectionProfile { type_id: engine_connect::profile::PRODUCTION.into(), ..Default::default() },
                );
            });
            let view = app.read(app_cx).find_datas.values().next().cloned().expect("the tab");
            view.update(app_cx, |view, cx| view.request(window, cx));
        })
        .unwrap();
        settle(&mut cx);
        shot(&mut cx, "confirm");
    }
}
