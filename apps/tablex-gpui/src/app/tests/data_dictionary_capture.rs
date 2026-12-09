// Offscreen captures of the tab an Export Data Dictionary runs in, through GPUI's headless renderer with the real text system. Dev-only:
//
//   TABLEX_CAPTURE_DIR=/abs/dir cargo test -p tablex-gpui --features bench,ui-scenarios \
//     capture_data_dictionary_run -- --ignored --nocapture --test-threads=1
//
// One PNG per state and theme, each started from the real dialog (Export closes it and opens the tab): `running` (the bar and
// "Read 3 / 8 objects" with Cancel), `done` (where the file is, Open / Reveal / Close), `failed` (the write error) and `cancelled`.

/// Held while a capture wants a run to wait for its fourth object.
static DICTIONARY_CAPTURE_HOLD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Eight tables; the fourth description waits while the hold is on.
struct HeldDictionaryReader {
    described: usize,
}

impl crate::app::schema_compare::SchemaReader for HeldDictionaryReader {
    fn list(&mut self) -> Result<Vec<(String, bool)>, String> {
        Ok(["accounts", "customers", "invoices", "order_lines", "orders", "products", "recent_orders", "suppliers"].iter().map(|name| ((*name).to_owned(), *name == "recent_orders")).collect())
    }

    fn describe(&mut self, name: &str) -> Result<Option<engine_driver_api::sql::TableProperties>, String> {
        while self.described >= 3 && DICTIONARY_CAPTURE_HOLD.load(std::sync::atomic::Ordering::Acquire) {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        self.described += 1;
        let column = |name: &str, data_type: &str, primary_key: bool| engine_driver_api::sql::TableColumn { name: name.into(), data_type: data_type.into(), nullable: !primary_key, primary_key, ..Default::default() };
        Ok(Some(engine_driver_api::sql::TableProperties { columns: vec![column("id", "bigint", true), column(&format!("{name}_name"), "text", false)], ..Default::default() }))
    }
}

/// Runs the capture frames until the newest run of `app` is in `phase`.
fn dictionary_capture_wait(cx: &mut gpui::HeadlessAppContext, handle: gpui::AnyWindowHandle, app: &gpui::Entity<AppRoot>, phase: &str) {
    for _ in 0..200 {
        let reached = cx.update(|app_cx| app.read(app_cx).data_dictionaries.values().next().is_some_and(|view| view.read(app_cx).snapshot().phase.starts_with(phase)));
        if reached {
            break;
        }
        shell_capture_frames(cx, handle);
    }
    shell_capture_frames(cx, handle);
}

#[test]
#[ignore = "writes PNGs to TABLEX_CAPTURE_DIR"]
fn capture_data_dictionary_run() {
    let Ok(dir) = std::env::var("TABLEX_CAPTURE_DIR") else {
        eprintln!("skipped: set TABLEX_CAPTURE_DIR to an absolute directory");
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).unwrap();
    let out = std::env::temp_dir().join(format!("tablex-dd-capture-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&out).unwrap();
    for (theme_name, mode) in [("light", gpui_component::ThemeMode::Light), ("dark", gpui_component::ThemeMode::Dark)] {
        for state in ["running", "done", "failed", "cancelled"] {
            let scenario = UiScenario::from_args(["tablex-gpui", "--ui-scenario", "connection-tree", "--ui-fixture", "sample"]).unwrap().unwrap();
            let (mut cx, handle, app) = lifecycle_capture_window(mode, scenario);
            DICTIONARY_CAPTURE_HOLD.store(state == "running" || state == "cancelled", std::sync::atomic::Ordering::Release);
            shell_capture_frames(&mut cx, handle);
            cx.update_window(handle, |_, window, app_cx| {
                app.update(app_cx, |this, cx| {
                    this.seed_connection_tree_scenario();
                    this.schema_compare_injected = Some(Arc::new(|_: &crate::app::data_transfer::Namespace| -> Box<dyn crate::app::schema_compare::SchemaReader> { Box::new(HeldDictionaryReader { described: 0 }) })
                        as Arc<crate::app::schema_compare::InjectedReader>);
                    let scope = crate::app::data_dictionary::Scope::Sql(crate::app::data_transfer::Namespace { connection: crate::ui_fixture::POSTGRES_ID.into(), database: "warehouse".into(), schema: "public".into() });
                    this.open_data_dictionary(scope, window, cx);
                });
            })
            .unwrap();
            let dialog = crate::app::data_dictionary::last_dialog().expect("the dialog opened");
            for _ in 0..200 {
                if cx.update(|app_cx| !dialog.read(app_cx).snapshot(app_cx).loading) {
                    break;
                }
                shell_capture_frames(&mut cx, handle);
            }
            shell_capture_frames(&mut cx, handle);
            let path = if state == "failed" { out.join("no-such-folder").join("warehouse-data-dictionary.md") } else { out.join(format!("warehouse-data-dictionary-{theme_name}-{state}.md")) };
            cx.update_window(handle, |_, window, app_cx| dialog.update(app_cx, |dialog, cx| dialog.start(path.clone(), window, cx))).unwrap();
            match state {
                "running" => dictionary_capture_wait(&mut cx, handle, &app, "Working 3/"),
                "done" => dictionary_capture_wait(&mut cx, handle, &app, "Done"),
                "failed" => dictionary_capture_wait(&mut cx, handle, &app, "Failed"),
                _ => {
                    dictionary_capture_wait(&mut cx, handle, &app, "Working 3/");
                    cx.update_window(handle, |_, _, app_cx| {
                        let view = app.read(app_cx).data_dictionaries.values().next().cloned().expect("a run");
                        view.update(app_cx, |view, cx| view.cancel_run(cx));
                    })
                    .unwrap();
                    shell_capture_frames(&mut cx, handle);
                }
            }
            let image = cx.capture_screenshot(handle).expect("the headless renderer draws the window");
            let target = dir.join(format!("dictionary-{state}-{theme_name}.png"));
            image.save(&target).unwrap();
            eprintln!("wrote {}", target.display());
            DICTIONARY_CAPTURE_HOLD.store(false, std::sync::atomic::Ordering::Release);
        }
    }
    let _ = std::fs::remove_dir_all(&out);
}
