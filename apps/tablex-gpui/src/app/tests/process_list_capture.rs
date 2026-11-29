// Offscreen captures of the Process List tab and the confirmation of killing a session, on the scripted server of `process_list.rs`
// (headless Metal renderer, real text system). Dev-only:
//
//   TABLEX_CAPTURE_DIR=/abs/dir cargo test -p tablex-gpui --features bench,ui-scenarios \
//     capture_process_list_screens -- --ignored --nocapture --test-threads=1

struct CapturedServer;

impl crate::app::process_list::ProcessSession for CapturedServer {
    fn rows(&mut self, _: &str) -> Result<crate::sql_account::catalog::TextRows, crate::sql_account::catalog::ReadError> {
        // A `pg_stat_activity` row, in the order the list query selects.
        let row = |pid: &str, user: &str, database: &str, state: &str, seconds: &str, own: bool, query: &str| -> Vec<Option<String>> {
            ["", "", "", "", "", "", "", "", "", "", "", "", "", ""]
                .iter()
                .enumerate()
                .map(|(index, _)| {
                    Some(match index {
                        0 => pid,
                        1 => user,
                        2 => database,
                        3 => "psql",
                        4 => "10.0.0.5",
                        5 => state,
                        8 => "2026-11-06 09:00:00",
                        10 => "2026-11-06 09:01:00",
                        11 => seconds,
                        12 => if own { "true" } else { "false" },
                        13 => query,
                        _ => "",
                    }
                    .to_owned())
                })
                .collect()
        };
        Ok(vec![
            row("101", "app", "shop", "active", "12.5", false, "SELECT pg_sleep(30)"),
            row("102", "reporting", "shop", "idle", "300", false, "COMMIT"),
            row("103", "tablex", "warehouse", "active", "0.001", true, "SELECT pid FROM pg_stat_activity"),
            row("104", "etl", "warehouse", "active", "3.0", false, "UPDATE orders SET paid = true"),
        ])
    }

    fn run(&mut self, _: &str) -> Result<(), crate::sql_account::catalog::ReadError> {
        Ok(())
    }
}

#[test]
#[ignore = "writes PNGs to TABLEX_CAPTURE_DIR"]
fn capture_process_list_screens() {
    let Ok(dir) = std::env::var("TABLEX_CAPTURE_DIR") else {
        eprintln!("skipped: set TABLEX_CAPTURE_DIR to an absolute directory");
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).unwrap();
    for (theme_name, mode) in [("light", gpui_component::ThemeMode::Light), ("dark", gpui_component::ThemeMode::Dark)] {
        let scenario = UiScenario::from_args(["tablex-gpui", "--ui-scenario", "connection-tree", "--ui-fixture", "sample"]).unwrap().unwrap();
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
            .open_window(capture_size((1280.0, 900.0)), |window, cx| {
                let view = cx.new(|cx| AppRoot::new_for_scenario(scenario, cx));
                cx.new(|cx| gpui_component::Root::new(view, window, cx))
            })
            .expect("the capture window opens");
        let handle: gpui::AnyWindowHandle = window.into();
        let root = window.entity(&cx).expect("root");
        let app = cx.update(|app| root.read(app).view().clone().downcast::<AppRoot>().expect("AppRoot"));
        capture_apply_locale(&mut cx, handle, &app);
        let settle = |cx: &mut gpui::HeadlessAppContext| {
            for _ in 0..40 {
                cx.run_until_parked();
                cx.update_window(handle, |_, window, _| window.refresh()).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
        };
        let shoot = |cx: &mut gpui::HeadlessAppContext, name: &str| {
            let image = cx.capture_screenshot(handle).expect("the headless renderer draws the window");
            let path = dir.join(format!("{name}-{theme_name}.png"));
            image.save(&path).expect("write the PNG");
            eprintln!("wrote {}", path.display());
        };
        settle(&mut cx);
        cx.update_window(handle, |_, window, app_cx| {
            app.update(app_cx, |this, cx| {
                this.process_list_injected = Some(std::sync::Arc::new(|| -> Box<dyn crate::app::process_list::ProcessSession> { Box::new(CapturedServer) })
                    as std::sync::Arc<crate::app::process_list::InjectedSession>);
                this.open_process_list(crate::ui_fixture::POSTGRES_ID, window, cx);
            })
        })
        .unwrap();
        settle(&mut cx);
        shoot(&mut cx, "process-list");
    }
}
