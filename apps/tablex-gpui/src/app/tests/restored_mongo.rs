// MongoDB tabs at launch and while their connection opens, on the real (not the fixture) path: the
// restored tab opens its connection once, waits without an alert, and a run made while the
// connection opens is sent once, when it is open.

use crate::aggregate::AggregateDraft;

const NO_SESSION: &str = "Driver session is not connected";
/// A server nothing listens on: the connect fails, soon.
const REFUSED_URI: &str = "mongodb://127.0.0.1:1/?serverSelectionTimeoutMS=200&connectTimeoutMS=200";

/// An app off the fixture with one saved MongoDB connection, a driver store and a session file of its own.
struct RestoredMongo<'a> {
    app: gpui::Entity<AppRoot>,
    visual: &'a mut gpui::VisualTestContext,
    key: String,
    dir: std::path::PathBuf,
    store_dir: Option<std::path::PathBuf>,
    /// A server that takes connections and never answers: a connect to it stays under way.
    _silent: Option<std::net::TcpListener>,
    _driver: Option<DriverCopy>,
}

impl Drop for RestoredMongo<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
        if let Some(store) = &self.store_dir {
            let _ = std::fs::remove_dir_all(store);
        }
    }
}

impl<'a> RestoredMongo<'a> {
    /// With the MongoDB driver installed, and a server that never answers.
    fn new(cx: &'a mut TestAppContext) -> Self {
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let uri = format!("mongodb://{}/?serverSelectionTimeoutMS=4000&connectTimeoutMS=4000", silent.local_addr().unwrap());
        let mut rig = Self::without_driver(cx, &uri);
        rig._silent = Some(silent);
        rig.install_driver();
        rig
    }

    fn without_driver(cx: &'a mut TestAppContext, uri: &str) -> Self {
        cx.dispatcher.allow_parking();
        let (app, visual) = sidebar_test_app(cx);
        visual.simulate_resize(gpui::size(gpui::px(1100.0), gpui::px(850.0)));
        settle(visual);
        let dir = tb_session_dir();
        let key = app.update(visual, |this, _| {
            this.scenario_ui.service = None;
            this.driver_ui.store = Arc::new(engine_driver_host::InstalledDriverStore::new(dir.join("drivers")));
            this.shell.session.path = Some(dir.join("tablex.db"));
            let id = uuid::Uuid::new_v4();
            this.saved_connections.push(SavedConnection {
                id,
                name: "restored".into(),
                uri: uri.into(),
                kind: ConnectionKind::Mongodb,
                save_password: false,
                is_pinned: false,
                disabled: false,
                ssh_tunnel: false,
                preset: tested_preset(),
            });
            id.to_string()
        });
        Self { app, visual, key, dir, store_dir: None, _silent: None, _driver: None }
    }

    fn install_driver(&mut self) {
        let copy = DriverCopy::of_app(&built_driver("dbengine-mongo", "abi-v2"), self.visual);
        let (store, store_dir) = driver_store_of(&copy.path, ConnectionKind::Mongodb, &["mongodb", "mongodb+srv"]);
        self.app.update(self.visual, |this, _| {
            this.driver_ui.store = Arc::new(store.clone());
            this.driver_ui.installed = drivers::DriverManagerUi::installed_ids(&store);
        });
        self.store_dir = Some(store_dir);
        self._driver = Some(copy);
    }

    /// Saves the tabs `open` makes, then starts from the saved file, as the app does at launch: no
    /// window yet to ask anything in. Returns the active tab.
    fn restart_with(&mut self, open: impl FnOnce(&mut AppRoot, &str, &mut gpui::Context<AppRoot>)) -> u64 {
        let key = self.key.clone();
        self.app.update(self.visual, |this, cx| {
            this.workspace = WorkspaceState::default();
            open(this, &key, cx);
            this.flush_session_blocking();
            this.workspace = WorkspaceState::default();
        });
        let tab = self.app.update(self.visual, |this, cx| {
            this.driver_runtime.window = None;
            this.restore_workspace_session(false, |_, _| {}, cx);
            this.reset_active_view();
            cx.notify();
            this.workspace.active_tab().expect("the restored tab").id
        });
        self.idle();
        tab
    }

    fn restart_with_find(&mut self) -> u64 {
        self.restart_with(|this, key, _| {
            open_find(this, key);
        })
    }

    fn restart_with_aggregate(&mut self, draft: AggregateDraft) -> u64 {
        self.restart_with(|this, key, cx| {
            this.open_aggregate_tab(key, "shop", "orders", draft, cx);
        })
    }

    /// Past the previews' debounce.
    fn idle(&mut self) {
        settle(self.visual);
        self.visual.executor().advance_clock(std::time::Duration::from_millis(1000));
        settle(self.visual);
    }

    /// What a connect that worked does to the app (`run_driver_connect`), for the attempt under way or a
    /// new one. The session is the SQLite driver's, a MongoDB one needs a server: enough to see what is
    /// sent, not what it answers.
    fn open_connection(&mut self, then: impl FnOnce(&mut AppRoot)) -> (DriverCopy, SqliteDb) {
        let copy = DriverCopy::of_app(&built_driver("dbengine-sqlite", ""), self.visual);
        let db = SqliteDb::new("SELECT 1;");
        let handle = engine_driver_host::DriverLoader
            .load_verified(&copy.path, &driver_sha256(&copy.path))
            .expect("the driver loads");
        let session = handle
            .connect(&engine_connect::preset::driver_connect_request(&db.uri(), tested_preset()))
            .expect("the driver connects");
        let engine_id = session.connection_id();
        let session = std::sync::Arc::new(engine_driver_host::SharedDriverSession::new(session));
        let key = self.key.clone();
        self.app.update(self.visual, |this, cx| {
            let attempt = match this.sessions.status(&key) {
                ConnectionStatus::Connecting => this.sessions.generation(&key),
                _ => this.sessions.begin_connect(&key),
            }
            .expect("an attempt");
            assert!(this.sessions.finish_connect(&key, attempt, Ok(())));
            this.driver_runtime.sessions.insert(key.clone(), session);
            this.driver_runtime.connection_ids.insert(key.clone(), engine_id);
            this.driver_runtime.session_handles.insert(key.clone(), handle);
            this.resume_pending_runs(&key, cx);
            this.rerun_tabs_after_reconnect(&key, cx);
            then(this);
        });
        (copy, db)
    }

    /// The connection's status, and how many connect attempts the app has started.
    fn connection(&self) -> (ConnectionStatus, Option<u64>) {
        self.app.read_with(self.visual, |this, _| (this.sessions.status(&self.key), this.sessions.generation(&self.key)))
    }

    /// Waits for the connect under way to fail; its error.
    fn wait_connect_failed(&mut self) -> String {
        let (app, key) = (self.app.clone(), self.key.clone());
        wait_until(self.visual, "the connect to fail", |visual| {
            app.read_with(visual, |this, _| matches!(this.sessions.status(&key), ConnectionStatus::Failed(_)))
        });
        settle(self.visual);
        let ConnectionStatus::Failed(error) = self.connection().0 else {
            unreachable!("waited for it");
        };
        error
    }

    fn status(&self, tab: u64) -> crate::query::QueryStatus {
        self.app.read_with(self.visual, |this, _| this.workspace.runtime(tab).unwrap().query.status().clone())
    }

    fn log(&self) -> String {
        self.app.read_with(self.visual, |this, _| this.error_log.log.export_text())
    }

    /// The status bar's alert (its text and how often it came), and how many entries wait to be seen.
    fn alerts(&self) -> (Option<(String, u32)>, u32) {
        self.app.read_with(self.visual, |this, _| {
            let latest = this.error_log.log.latest_attention().map(|entry| (entry.message.to_string(), entry.repeat));
            (latest, this.error_log.log.unseen_count())
        })
    }

    fn assert_no_alert(&self) {
        assert_eq!(self.alerts(), (None, 0));
        assert!(!self.log().contains(NO_SESSION), "{}", self.log());
    }

    /// The one alert is the connect's own error (the log keeps the driver's code apart from its text).
    fn assert_only_alert(&self, error: &str) {
        let (latest, unseen) = self.alerts();
        let (message, repeat) = latest.expect("an alert");
        assert!(error.ends_with(&message), "{message} / {error}");
        assert_eq!((repeat, unseen), (1, 1), "{}", self.log());
        assert!(!self.log().contains(NO_SESSION), "{}", self.log());
    }

    fn shows(&mut self, selector: &'static str) -> bool {
        self.visual.debug_bounds(selector).is_some()
    }

    fn wait_finished(&mut self, tab: u64) {
        let app = self.app.clone();
        wait_until(self.visual, "the sent run", |visual| {
            app.read_with(visual, |this, _| !matches!(this.workspace.runtime(tab).unwrap().query.status(), crate::query::QueryStatus::Running { .. }))
        });
        settle(self.visual);
    }
}

fn open_find(this: &mut AppRoot, key: &str) -> u64 {
    this.workspace.open_query_tab_with_metadata(
        "orders",
        TabMetadata {
            connection_id: key.into(),
            database: "shop".into(),
            collection: "orders".into(),
            query_mode: Some(QueryMode::MongoFind),
            ..Default::default()
        },
    )
}

/// The one run waiting for the connection, sent once the connection opens: the run itself, not a
/// second one beside or after it.
fn open_and_expect_the_queued_run(rig: &mut RestoredMongo, tab: u64) {
    let crate::query::QueryStatus::Running { run: queued } = rig.status(tab) else {
        panic!("the run waits: {:?}", rig.status(tab));
    };
    rig.app.read_with(rig.visual, |this, _| {
        assert!(this.query_tasks.pending_runs.contains_key(&tab));
        assert!(this.driver_runtime.query_operations.is_empty(), "nothing is sent yet");
    });
    let _open = rig.open_connection(|this| {
        assert!(this.query_tasks.pending_runs.is_empty());
        assert!(this.driver_runtime.query_operations.contains_key(&tab));
        let status = this.workspace.runtime(tab).unwrap().query.status().clone();
        assert!(matches!(status, crate::query::QueryStatus::Running { run } if run == queued), "{status:?}");
    });
    rig.wait_finished(tab);
}

#[gpui::test]
fn a_restored_mongo_find_opens_its_connection_once_and_loads_without_an_alert(cx: &mut TestAppContext) {
    let mut rig = RestoredMongo::new(cx);
    let tab = rig.restart_with_find();
    assert_eq!(rig.connection(), (ConnectionStatus::Connecting, Some(1)), "one attempt");
    rig.assert_no_alert();
    open_and_expect_the_queued_run(&mut rig, tab);
    assert_eq!(rig.connection(), (ConnectionStatus::Connected, Some(1)));
}

#[gpui::test]
fn a_mongo_find_run_again_while_its_connection_opens_is_sent_once(cx: &mut TestAppContext) {
    let mut rig = RestoredMongo::new(cx);
    let tab = rig.restart_with_find();
    rig.app.update(rig.visual, |this, cx| {
        this.run_tab_query(tab, cx);
        this.run_tab_query(tab, cx);
    });
    settle(rig.visual);
    rig.assert_no_alert();
    open_and_expect_the_queued_run(&mut rig, tab);
}

#[gpui::test]
fn a_restored_mongo_find_whose_connect_fails_alerts_once_with_the_connects_error(cx: &mut TestAppContext) {
    let mut rig = RestoredMongo::without_driver(cx, REFUSED_URI);
    rig.install_driver();
    let tab = rig.restart_with_find();
    let error = rig.wait_connect_failed();
    assert_eq!(rig.connection().1, Some(1), "one attempt");
    let status = rig.status(tab);
    assert!(matches!(&status, crate::query::QueryStatus::Failed(message) if *message == error), "{status:?} / {error}");
    rig.assert_only_alert(&error);
    assert!(rig.visual.debug_bounds("connection-lost-reconnect").is_some(), "the tab offers to connect");

    // Reconnect, and a Refresh before it has answered: the same error, on the tab and nowhere else.
    rig.app.update(rig.visual, |this, cx| {
        this.retry_connection(tab, cx);
        this.run_tab_query(tab, cx);
        assert!(this.query_tasks.pending_runs.contains_key(&tab));
    });
    let error = rig.wait_connect_failed();
    let status = rig.status(tab);
    assert!(matches!(&status, crate::query::QueryStatus::Failed(message) if *message == error), "{status:?} / {error}");
    assert!(!rig.log().contains(NO_SESSION), "{}", rig.log());
}

#[gpui::test]
fn a_restored_mongo_find_without_its_driver_loads_once_a_connection_opens(cx: &mut TestAppContext) {
    let mut rig = RestoredMongo::without_driver(cx, REFUSED_URI);
    let tab = rig.restart_with_find();
    let error = rig.wait_connect_failed();
    assert!(error.contains("not installed"), "{error}");
    rig.assert_only_alert(&error);

    let _open = rig.open_connection(|this| {
        assert!(this.driver_runtime.query_operations.contains_key(&tab), "the tab loads once it can");
    });
    rig.wait_finished(tab);
}

#[gpui::test]
fn a_restored_mongo_find_that_cannot_start_to_connect_waits_and_loads_once(cx: &mut TestAppContext) {
    // A password to type, and no window yet to ask in: the attempt ends as it starts.
    let mut rig = RestoredMongo::without_driver(cx, "mongodb://reader@127.0.0.1:1/");
    let tab = rig.restart_with_find();
    let (ConnectionStatus::Failed(error), Some(1)) = rig.connection() else {
        panic!("{:?}", rig.connection());
    };
    rig.assert_only_alert(&error);
    let status = rig.status(tab);
    assert!(!matches!(status, crate::query::QueryStatus::Failed(_) | crate::query::QueryStatus::Running { .. }), "{status:?}");

    let _open = rig.open_connection(|this| {
        assert!(this.driver_runtime.query_operations.contains_key(&tab), "the parked tab loads once it can");
        assert!(this.connection_ui.load_on_connect.is_empty(), "and only once");
    });
    rig.wait_finished(tab);
}

#[gpui::test]
fn a_restored_mongo_find_of_a_disabled_connection_starts_no_attempt(cx: &mut TestAppContext) {
    let mut rig = RestoredMongo::without_driver(cx, REFUSED_URI);
    rig.app.update(rig.visual, |this, _| this.saved_connections.last_mut().unwrap().disabled = true);
    let tab = rig.restart_with_find();
    assert_eq!(rig.connection(), (ConnectionStatus::Disconnected, None));
    rig.assert_no_alert();

    let _open = rig.open_connection(|this| {
        assert!(this.driver_runtime.query_operations.contains_key(&tab));
    });
    rig.wait_finished(tab);
}

#[gpui::test]
fn inactive_and_script_mongo_tabs_start_no_attempt_at_launch(cx: &mut TestAppContext) {
    let mut rig = RestoredMongo::without_driver(cx, REFUSED_URI);
    rig.restart_with(|this, key, cx| {
        open_find(this, key);
        this.open_aggregate_tab(key, "shop", "orders", AggregateDraft::default(), cx);
        this.workspace.open_query_tab_with_metadata(
            "script",
            TabMetadata { connection_id: key.into(), query_mode: Some(QueryMode::MongoScript), ..Default::default() },
        );
    });
    assert_eq!(rig.connection(), (ConnectionStatus::Disconnected, None));
    rig.assert_no_alert();
}

#[gpui::test]
fn a_restored_aggregate_tab_opens_its_connection_and_previews_once(cx: &mut TestAppContext) {
    let mut rig = RestoredMongo::new(cx);
    let tab = rig.restart_with_aggregate(AggregateDraft::default());
    assert_eq!(rig.connection(), (ConnectionStatus::Connecting, Some(1)), "one attempt");
    assert_eq!(main_preview(&rig, tab), Some(super::aggregate::PreviewStatus::Loading));
    rig.app.read_with(rig.visual, |this, _| assert_eq!(this.aggregate_ui.running_count(tab), 0, "nothing is sent yet"));
    rig.assert_no_alert();

    let _open = rig.open_connection(|_| {});
    rig.idle();
    let app = rig.app.clone();
    wait_until(rig.visual, "the preview", |visual| app.read_with(visual, |this, _| this.aggregate_ui.running_count(tab) == 0));
    rig.idle();
    // The stand-in refuses the pipeline: one preview, so its refusal came once.
    assert!(matches!(main_preview(&rig, tab), Some(super::aggregate::PreviewStatus::Failed(_))), "it was asked");
    let (latest, unseen) = rig.alerts();
    assert_eq!((latest.map(|(_, repeat)| repeat), unseen), (Some(1), 1), "{}", rig.log());
}

#[gpui::test]
fn a_restored_aggregate_tab_whose_connect_fails_alerts_once_with_the_connects_error(cx: &mut TestAppContext) {
    let mut rig = RestoredMongo::without_driver(cx, REFUSED_URI);
    rig.install_driver();
    rig.restart_with_aggregate(AggregateDraft::default());
    let error = rig.wait_connect_failed();
    rig.idle();
    assert_eq!(rig.connection().1, Some(1), "one attempt");
    rig.assert_only_alert(&error);
    assert!(rig.shows("connection-lost-placeholder") && rig.shows("connection-lost-reconnect"), "the pane offers to connect");
    assert!(!rig.shows("agg-preview-loading"), "nothing is loading");
}

#[gpui::test]
fn a_restored_aggregate_tab_with_previews_off_starts_no_attempt(cx: &mut TestAppContext) {
    let mut rig = RestoredMongo::without_driver(cx, REFUSED_URI);
    let mut draft = AggregateDraft::default();
    draft.preview = false;
    rig.restart_with_aggregate(draft);
    assert_eq!(rig.connection(), (ConnectionStatus::Disconnected, None));
    rig.assert_no_alert();
}

#[gpui::test]
fn an_aggregate_rerun_while_its_connection_opens_waits_for_it(cx: &mut TestAppContext) {
    let mut rig = RestoredMongo::new(cx);
    let tab = rig.restart_with_aggregate(AggregateDraft::default());
    rig.app.update(rig.visual, |this, cx| this.run_tab_query(tab, cx));
    settle(rig.visual);
    rig.assert_no_alert();
    open_and_expect_the_queued_run(&mut rig, tab);
}

/// The restored aggregate tab's main preview slot: its status, once one was asked for.
fn main_preview(rig: &RestoredMongo, tab: u64) -> Option<super::aggregate::PreviewStatus> {
    rig.app.read_with(rig.visual, |this, _| {
        this.aggregate_ui.tab(tab).and_then(|ui| ui.slot(super::aggregate::SlotKey::Main)).map(|slot| slot.status.clone())
    })
}

fn staged_draft() -> AggregateDraft {
    let mut draft = AggregateDraft::default();
    draft.set_mode(crate::aggregate::EditorMode::Stages).expect("an empty pipeline has stages");
    draft.add_stage_after(None, "$match");
    draft
}

#[gpui::test]
fn a_preview_pane_shows_loading_while_connecting_and_the_connection_once_the_attempt_is_cancelled(cx: &mut TestAppContext) {
    let mut rig = RestoredMongo::new(cx);
    let tab = rig.restart_with_aggregate(AggregateDraft::default());
    assert_eq!(main_preview(&rig, tab), Some(super::aggregate::PreviewStatus::Loading));
    assert!(rig.shows("agg-preview-loading"));
    assert!(!rig.shows("connection-lost-placeholder"));

    let key = rig.key.clone();
    rig.app.update(rig.visual, |this, cx| {
        let attempt = this.sessions.generation(&key).unwrap();
        this.cancel_password_attempt(&key, attempt, cx);
    });
    rig.idle();
    assert!(rig.shows("connection-lost-placeholder") && rig.shows("connection-lost-reconnect"));
    assert!(!rig.shows("agg-preview-loading"), "nothing is loading");
    rig.assert_no_alert();
}

#[gpui::test]
fn a_staged_aggregate_tab_shows_the_connection_once_the_connect_fails(cx: &mut TestAppContext) {
    let mut rig = RestoredMongo::without_driver(cx, REFUSED_URI);
    rig.install_driver();
    rig.restart_with_aggregate(staged_draft());
    let error = rig.wait_connect_failed();
    rig.idle();
    assert!(rig.shows("agg-stages"));
    assert!(rig.shows("connection-lost-banner") && rig.shows("connection-lost-reconnect"));
    rig.assert_only_alert(&error);
}

#[gpui::test]
fn a_restored_aggregate_tab_says_its_pipeline_does_not_parse_without_a_server(cx: &mut TestAppContext) {
    let mut rig = RestoredMongo::without_driver(cx, REFUSED_URI);
    rig.install_driver();
    let mut draft = AggregateDraft::default();
    draft.text = "[{ $match: ".into();
    let tab = rig.restart_with_aggregate(draft);
    let error = rig.wait_connect_failed();
    rig.idle();
    assert_eq!(main_preview(&rig, tab), Some(super::aggregate::PreviewStatus::Invalid));
    assert!(rig.shows("agg-preview-invalid"), "Fix the pipeline");
    assert!(!rig.shows("agg-preview-loading"));
    rig.assert_only_alert(&error);
}

#[gpui::test]
fn a_sample_of_an_older_pipeline_does_not_stay_after_a_reconnect_fails(cx: &mut TestAppContext) {
    let mut rig = RestoredMongo::new(cx);
    let tab = rig.restart_with_aggregate(AggregateDraft::default());
    let _open = rig.open_connection(|_| {});
    rig.idle();
    let app = rig.app.clone();
    wait_until(rig.visual, "the preview", |visual| app.read_with(visual, |this, _| this.aggregate_ui.running_count(tab) == 0));
    rig.app.update(rig.visual, |this, cx| {
        this.answer_main_preview(tab, &[bson::doc! { "total": 1 }]);
        cx.notify();
    });
    settle(rig.visual);
    assert!(rig.shows("agg-preview-tree"));

    // The connection goes, a reconnect is under way, and the pipeline is edited.
    let key = rig.key.clone();
    rig.app.update(rig.visual, |this, cx| {
        this.disconnect_connection(&key, cx);
        this.retry_connection(tab, cx);
        let draft = this.workspace.tab_mut(tab).unwrap().aggregate.as_mut().unwrap();
        draft.text = r#"[{ "$limit": 1 }]"#.into();
        draft.revision += 1;
        this.schedule_aggregate_preview(tab, cx);
    });
    rig.idle();
    assert_eq!(rig.connection().0, ConnectionStatus::Connecting);
    assert_eq!(main_preview(&rig, tab), Some(super::aggregate::PreviewStatus::Loading));
    rig.wait_connect_failed();
    rig.idle();
    assert!(rig.shows("connection-lost-placeholder"));
    assert!(!rig.shows("agg-preview-tree"), "the old pipeline's sample is gone from the pane");

    // Once a connection opens, the edited pipeline is asked for.
    let _again = rig.open_connection(|_| {});
    rig.idle();
    let app = rig.app.clone();
    wait_until(rig.visual, "the edited preview", |visual| app.read_with(visual, |this, _| this.aggregate_ui.running_count(tab) == 0));
    assert!(matches!(main_preview(&rig, tab), Some(super::aggregate::PreviewStatus::Failed(_))), "the stand-in was asked");
    assert!(!rig.log().contains(NO_SESSION), "{}", rig.log());
}

#[gpui::test]
fn a_parked_find_run_and_cancelled_while_connecting_does_not_load_later(cx: &mut TestAppContext) {
    let mut rig = RestoredMongo::without_driver(cx, REFUSED_URI);
    rig.app.update(rig.visual, |this, _| this.saved_connections.last_mut().unwrap().disabled = true);
    let tab = rig.restart_with_find();
    let key = rig.key.clone();
    rig.app.update(rig.visual, |this, cx| {
        assert!(this.connection_ui.load_on_connect.contains(&tab));
        this.sessions.begin_connect(&key).expect("an attempt");
        this.run_tab_query(tab, cx);
        this.cancel_tab_query(tab, cx);
    });
    let _open = rig.open_connection(|this| {
        assert!(this.driver_runtime.query_operations.is_empty(), "the cancelled run does not come back");
    });
    assert!(matches!(rig.status(tab), crate::query::QueryStatus::Cancelled), "{:?}", rig.status(tab));
}

#[gpui::test]
fn closing_a_parked_find_forgets_it(cx: &mut TestAppContext) {
    let mut rig = RestoredMongo::without_driver(cx, REFUSED_URI);
    rig.app.update(rig.visual, |this, _| this.saved_connections.last_mut().unwrap().disabled = true);
    let tab = rig.restart_with_find();
    rig.app.update(rig.visual, |this, cx| {
        assert!(this.connection_ui.load_on_connect.contains(&tab));
        this.close_tab(tab, cx);
        assert!(this.connection_ui.load_on_connect.is_empty());
    });
}

#[gpui::test]
fn two_next_clicks_while_a_page_waits_for_its_connection_move_one_page(cx: &mut TestAppContext) {
    let mut rig = RestoredMongo::new(cx);
    let tab = rig.restart_with_find();
    rig.app.update(rig.visual, |this, cx| {
        this.cancel_tab_query(tab, cx);
        this.workspace.runtime_mut(tab).unwrap().pagination.set_driver_page(None, false, true);
        this.page_tab_query(tab, true, cx);
        this.page_tab_query(tab, true, cx);
        assert_eq!(this.workspace.runtime(tab).unwrap().pagination.page(), 1);
        assert!(this.query_tasks.pending_runs.contains_key(&tab));
    });
    open_and_expect_the_queued_run(&mut rig, tab);
}
