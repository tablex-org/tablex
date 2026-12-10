// Offscreen captures of the Explain plan view, rendered through GPUI's headless Metal renderer with the
// real text system (no desktop session needed, unlike scripts/capture-gpui.py). Dev-only:
//
//   TABLEX_CAPTURE_DIR=/abs/dir cargo test -p tablex-gpui --features bench,ui-scenarios \
//     capture_explain_screens -- --ignored --nocapture --test-threads=1
//
// Each screen shows an `engine-plan` fixture (captured from the dedicated test containers) as the plan of a SQL
// tab, through the real completion path of an Explain run, and writes one PNG per screen and theme:
// `plan-postgres-analyze` (a node selected, with its detail pane), `plan-mysql-analyze` (nodes whose estimate is off by more than 10x, highlighted),
// `plan-mysql-estimate` (costs only, no actuals), `plan-postgres-raw` (the Raw view of the same plan), and the Diagram:
// `plan-diagram-postgres` (a node selected, as a plan opens) and `plan-diagram-postgres-fit` (the same after Fit),
// `plan-diagram-mysql` (the misestimate markers), `plan-diagram-sqlite` (no costs, no tint),
// `plan-diagram-large` (a 400 node Analyze plan after Fit), `plan-diagram-large-open` (as it opens), `plan-diagram-large-zoom` (natural size),
// `plan-diagram-huge` (10 000 nodes after Fit) and `plan-diagram-collapsed` (a collapsed node with its hidden count).

#[test]
#[ignore = "writes PNGs to TABLEX_CAPTURE_DIR"]
fn capture_explain_screens() {
    let Ok(dir) = std::env::var("TABLEX_CAPTURE_DIR") else {
        eprintln!("skipped: set TABLEX_CAPTURE_DIR to an absolute directory");
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).unwrap();
    /// What the screen shows of the plan.
    #[derive(Clone, Copy)]
    enum Show {
        Tree,
        Raw,
        /// The diagram as a plan opens.
        Diagram,
        /// The diagram after Fit: the whole plan.
        DiagramFit,
        /// The diagram at a zoom, a point of the plan at its top left.
        DiagramAt(f32, f32, f32),
        /// The diagram with node 1 collapsed.
        DiagramCollapsed,
    }
    use Show::*;
    // (file name, kind, dialect, mode, fixture (`synthetic:N` for N generated nodes), selected node, what it shows)
    let screens = [
        (
            "plan-postgres-analyze",
            ConnectionKind::Postgres,
            ExplainDialect::Postgres,
            ExplainMode::Analyze,
            "postgres/cte_analyze.json",
            Some(3),
            Tree,
        ),
        (
            "plan-mysql-estimate",
            ConnectionKind::Mysql,
            ExplainDialect::MySql,
            ExplainMode::Estimate,
            "mysql/join_estimate.json",
            Some(1),
            Tree,
        ),
        (
            "plan-mysql-analyze",
            ConnectionKind::Mysql,
            ExplainDialect::MySql,
            ExplainMode::Analyze,
            "mysql/union_analyze.txt",
            Some(1),
            Tree,
        ),
        (
            "plan-postgres-raw",
            ConnectionKind::Postgres,
            ExplainDialect::Postgres,
            ExplainMode::Analyze,
            "postgres/cte_analyze.json",
            None,
            Raw,
        ),
        (
            "plan-diagram-postgres",
            ConnectionKind::Postgres,
            ExplainDialect::Postgres,
            ExplainMode::Analyze,
            "postgres/cte_analyze.json",
            Some(3),
            Diagram,
        ),
        (
            "plan-diagram-mysql",
            ConnectionKind::Mysql,
            ExplainDialect::MySql,
            ExplainMode::Analyze,
            "mysql/union_analyze.txt",
            Some(1),
            DiagramAt(1.0, -20.0, -20.0),
        ),
        (
            "plan-diagram-sqlite",
            ConnectionKind::Sqlite,
            ExplainDialect::Sqlite,
            ExplainMode::Estimate,
            "sqlite/join_estimate.tsv",
            None,
            DiagramAt(1.0, -20.0, -20.0),
        ),
        (
            "plan-diagram-postgres-fit",
            ConnectionKind::Postgres,
            ExplainDialect::Postgres,
            ExplainMode::Analyze,
            "postgres/cte_analyze.json",
            Some(3),
            DiagramFit,
        ),
        (
            "plan-diagram-large",
            ConnectionKind::Postgres,
            ExplainDialect::Postgres,
            ExplainMode::Analyze,
            "synthetic:400",
            Some(17),
            DiagramFit,
        ),
        (
            "plan-diagram-large-open",
            ConnectionKind::Postgres,
            ExplainDialect::Postgres,
            ExplainMode::Analyze,
            "synthetic:400",
            Some(17),
            Diagram,
        ),
        (
            "plan-diagram-large-zoom",
            ConnectionKind::Postgres,
            ExplainDialect::Postgres,
            ExplainMode::Analyze,
            "synthetic:400",
            Some(17),
            DiagramAt(1.0, 560.0, 240.0),
        ),
        (
            "plan-diagram-huge",
            ConnectionKind::Postgres,
            ExplainDialect::Postgres,
            ExplainMode::Analyze,
            "synthetic:10000",
            None,
            DiagramFit,
        ),
        (
            "plan-diagram-collapsed",
            ConnectionKind::Postgres,
            ExplainDialect::Postgres,
            ExplainMode::Estimate,
            "postgres/cte_estimate.json",
            Some(1),
            DiagramCollapsed,
        ),
    ];
    for (theme_name, mode) in [("light", gpui_component::ThemeMode::Light), ("dark", gpui_component::ThemeMode::Dark)] {
        for (name, kind, dialect, explain_mode, fixture, selected, show) in screens {
            let scenario = UiScenario::from_args(["tablex-gpui", "--ui-scenario", "result-grid", "--ui-fixture", "sample"])
                .unwrap()
                .unwrap();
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
            let plan = match fixture.strip_prefix("synthetic:") {
                Some(count) => crate::plan_view::fixtures::synthetic(count.parse().unwrap()),
                None => crate::plan_view::fixtures::plan(dialect, explain_mode, fixture),
            };
            let statement = explain_sql(dialect, explain_mode, "SELECT * FROM orders o JOIN order_items i ON i.order_id = o.id", true)
                .unwrap()
                .sql;
            cx.update_window(handle, |_, _, app_cx| {
                app.update(app_cx, |this, cx| {
                    let saved = explain_connection(kind);
                    let key = saved.id.to_string();
                    this.saved_connections.push(saved);
                    let epoch = this.sessions.begin_connect(&key).unwrap();
                    this.sessions.finish_connect(&key, epoch, Ok(()));
                    let tab = this.workspace.open_query_tab_with_metadata(
                        "orders report",
                        TabMetadata {
                            connection_id: key.clone(),
                            ..Default::default()
                        },
                    );
                    this.workspace.tab_mut(tab).unwrap().sql =
                        "SELECT * FROM orders o JOIN order_items i ON i.order_id = o.id".into();
                    this.workspace.activate_tab(tab);
                    let run = this.workspace.runtime_mut(tab).unwrap().query.begin().unwrap();
                    this.query_tasks.registry.register(tab, run);
                    let explain = ExplainRun { dialect, mode: explain_mode, read_only: true };
                    let request = SqlRun {
                        tab_id: tab,
                        kind: RunKind::Explain(explain),
                        connection: key,
                        sql: statement.clone(),
                        database: String::new(),
                        collection: String::new(),
                        limit: drivers::EXPLAIN_ROW_LIMIT,
                        offset: 0,
                        confirmed: false,
                        read_only: false,
                    };
                    this.finish_explain_run(run, request, explain, Ok(plan), cx);
                    if let Some(node) = selected {
                        this.select_plan_node(tab, node, cx);
                    }
                    match show {
                        Raw => this.set_plan_raw(tab, true, cx),
                        Tree => {}
                        Diagram | DiagramFit | DiagramAt(..) | DiagramCollapsed => this.set_plan_diagram(tab, true, cx),
                    }
                    if matches!(show, DiagramCollapsed) {
                        this.toggle_plan_node(tab, 1, cx);
                    }
                    cx.notify();
                });
            })
            .unwrap();
            for _ in 0..30 {
                cx.run_until_parked();
                cx.update_window(handle, |_, window, _| window.refresh()).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            // The diagram measures its area on the first frame and fits on the next: a view at a zoom is set after.
            if let DiagramAt(zoom, x, y) = show {
                cx.update_window(handle, |_, _, app_cx| {
                    app.update(app_cx, |this, cx| {
                        let tab = this.workspace.active_tab().expect("the tab").id;
                        let state = &mut this.view_mut(tab).plan_diagram;
                        let min_zoom = state.viewport.min_zoom;
                        state.set_viewport(crate::app::results::diagram::layout::Viewport {
                            origin: crate::app::results::diagram::layout::DiagramPoint { x, y },
                            zoom,
                            min_zoom,
                        });
                        this.notify_tab(tab, cx);
                    });
                })
                .unwrap();
                for _ in 0..10 {
                    cx.run_until_parked();
                    cx.update_window(handle, |_, window, _| window.refresh()).unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
            }
            // Fit is pressed once the diagram has measured its area (before that it has no state to keep it in).
            if matches!(show, DiagramFit) {
                cx.update_window(handle, |_, _, app_cx| {
                    app.update(app_cx, |this, cx| {
                        let tab = this.workspace.active_tab().expect("the tab").id;
                        this.plan_diagram_fit(tab, cx);
                    });
                })
                .unwrap();
                for _ in 0..10 {
                    cx.run_until_parked();
                    cx.update_window(handle, |_, window, _| window.refresh()).unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
            }
            let image = cx.capture_screenshot(handle).expect("the headless renderer draws the window");
            let path = dir.join(format!("{name}-{theme_name}.png"));
            image.save(&path).expect("write the PNG");
            eprintln!("wrote {}", path.display());
        }
    }
}
