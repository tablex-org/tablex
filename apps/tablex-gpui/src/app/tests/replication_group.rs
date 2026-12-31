// The central Replication page: the real tab opened against a scripted PostgreSQL
// session, explicit topology fixtures, the status map and its health runs, and saved
// sidebar clusters in a temp store. Read-only: no test writes to a server.

use crate::app::dashboard::{DashSession, Injected};
use crate::app::replication_group::checks;
use crate::app::replication_group::clusters::record_link_names;
use crate::app::replication_group::discover::{Conninfo, DiscoverReply, NodeSnapshot, SenderSnapshot, SubSnapshot};
use crate::app::replication_group::model::{body_json, Group, GroupBody, LinkName, NodeId, NodeRef, Topology};
use crate::app::replication_group::DISCOVERY_DRAFT_ID;
use crate::sql_account::catalog::{ReadError, TextRows};

/// One scripted node: what each constant read answers, by a needle of the statement.
#[derive(Default)]
struct ScriptedNode {
    answers: Vec<(&'static str, Result<TextRows, ReadError>)>,
    statements: Vec<String>,
    health_databases: Vec<String>,
    discovery: Option<Result<serde_json::Value, ReadError>>,
    discovery_requests: Vec<serde_json::Value>,
}

type NodeState = std::sync::Arc<std::sync::Mutex<ScriptedNode>>;

struct FakeSession(NodeState);

impl DashSession for FakeSession {
    fn rows(&mut self, sql: &str) -> Result<TextRows, ReadError> {
        let mut state = self.0.lock().unwrap();
        state.statements.push(sql.to_owned());
        if let Some((_, answer)) = state.answers.iter().find(|(needle, _)| *needle == sql) {
            return answer.clone();
        }
        for (needle, answer) in &state.answers {
            if sql.contains(needle) {
                return answer.clone();
            }
        }
        Err(ReadError::Malformed(format!("no scripted answer for: {sql}")))
    }

    fn redis_info(&mut self) -> Result<String, ReadError> {
        Err(ReadError::Malformed("this is not a Redis session".into()))
    }

    fn server_status(&mut self) -> Result<serde_json::Value, ReadError> {
        Err(ReadError::Malformed("this is not a MongoDB session".into()))
    }

    /// The scripted health reply: the same constant reads the linked path ran, parsed
    /// by the engine's own parser and serialized as the driver's reply. The fixtures
    /// stay row-level; the app under test goes through the driver adapter.
    fn driver_replication_health(&mut self, database: &str) -> Option<Result<serde_json::Value, ReadError>> {
        self.0.lock().unwrap().health_databases.push(database.to_string());
        let identity = self.rows(checks::IDENTITY_SQL);
        let errors = if checks::error_counters_supported(&identity) {
            self.rows(checks::ERRORS_SQL)
        } else {
            Ok(Vec::new())
        };
        let rows = checks::CheckRows {
            identity,
            cluster: self.rows(checks::CLUSTER_SQL),
            subscriptions: self.rows(checks::SUBSCRIPTIONS_SQL),
            workers: self.rows(checks::WORKERS_SQL),
            errors,
            slots: self.rows(checks::SLOTS_SQL),
            publications: self.rows(checks::PUBLICATIONS_SQL),
        };
        let health = checks::node_health(&rows);
        Some(Ok(serde_json::to_value(health).expect("the health serializes")))
    }

    fn driver_replication_discover(&mut self, request: &serde_json::Value) -> Option<Result<serde_json::Value, ReadError>> {
        let mut state = self.0.lock().unwrap();
        state.discovery_requests.push(request.clone());
        Some(state.discovery.clone().unwrap_or_else(|| {
            Err(ReadError::Malformed("no scripted discovery reply".to_string()))
        }))
    }
}

fn row(cells: &[&str]) -> Vec<Option<String>> {
    cells.iter().map(|cell| Some((*cell).to_owned())).collect()
}

fn scripted(answers: Vec<(&'static str, TextRows)>) -> NodeState {
    std::sync::Arc::new(std::sync::Mutex::new(ScriptedNode {
        answers: answers.into_iter().map(|(needle, rows)| (needle, Ok(rows))).collect(),
        statements: Vec::new(),
        health_databases: Vec::new(),
        discovery: None,
        discovery_requests: Vec::new(),
    }))
}

fn with_discovery(node: NodeState, snapshot: NodeSnapshot) -> NodeState {
    let reply = DiscoverReply { snapshot, notes: Vec::new() };
    node.lock().unwrap().discovery = Some(Ok(serde_json::to_value(reply).expect("the discovery reply serializes")));
    node
}

/// The fixture app whose injected sessions script `nodes` in the order they open: one
/// per opened session, in target order. The counted variant also reports session opens.
fn rig_counted(
    cx: &mut TestAppContext,
    nodes: Vec<NodeState>,
) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext, std::sync::Arc<std::sync::Mutex<usize>>) {
    let (app, visual, _, _) = oa_pg(cx);
    // Coordinate clicks need the whole editor and map in one window.
    visual.simulate_resize(gpui::size(gpui::px(1280.0), gpui::px(1200.0)));
    let nodes = std::sync::Arc::new(nodes);
    let opened = std::sync::Arc::new(std::sync::Mutex::new(0usize));
    let (make_nodes, make_opened) = (std::sync::Arc::clone(&nodes), std::sync::Arc::clone(&opened));
    app.update(visual, |this, _| {
        this.dashboard_injected = Some(std::sync::Arc::new(Injected {
            make: Box::new(move || {
                let mut opened = make_opened.lock().unwrap();
                let index = *opened;
                *opened += 1;
                let node = make_nodes[index.min(make_nodes.len().saturating_sub(1))].clone();
                Box::new(FakeSession(node)) as Box<dyn DashSession>
            }),
            clock: std::sync::Arc::new(|| 0.0),
        }));
    });
    (app, visual, opened)
}

fn rig(cx: &mut TestAppContext, nodes: Vec<NodeState>) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext) {
    let (app, visual, _) = rig_counted(cx, nodes);
    (app, visual)
}

fn menu_has(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &NavigatorNodeId, selector: &'static str) -> bool {
    settle(visual);
    let index = app.read_with(visual, |this, _| this.navigator.visible_index(id)).unwrap_or_else(|| panic!("{id:?} is a visible row"));
    right_click_row(visual, index);
    settle(visual);
    let found = visual.debug_bounds(selector).is_some();
    visual.simulate_keystrokes("escape");
    settle(visual);
    found
}

/// Opens the singleton page and points both its view and the sidebar actions at one
/// isolated store. Setting only `view.db` would make a save reload the sidebar from
/// the user's real store instead.
fn open_on_store(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, db: &std::path::Path) {
    app.update(visual, |this, _| this.replication_groups.db = Some(db.to_path_buf()));
    let existing = app.read_with(visual, |this, _| this.replication_groups.view.clone());
    if let Some(view) = existing {
        view.update(visual, |view, _| view.db = db.to_path_buf());
    }
    visual.update(|window, cx| app.update(cx, |this, cx| this.open_replication_groups(window, cx)));
    settle(visual);
}

fn click_row(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &NavigatorNodeId) {
    settle(visual);
    let index = app.read_with(visual, |this, _| this.navigator.visible_index(id)).unwrap_or_else(|| panic!("{id:?} is a visible row"));
    let selector: &'static str = Box::leak(format!("sidebar-row-{index}").into_boxed_str());
    oa_click(visual, selector);
    settle(visual);
}

fn type_group_name(visual: &mut gpui::VisualTestContext, text: &str) {
    let bounds = visual.debug_bounds("replication-group-name").expect("the draft name input is rendered");
    visual.simulate_click(bounds.center(), Default::default());
    visual.simulate_keystrokes("secondary-a");
    visual.simulate_input(text);
    settle(visual);
}

fn double_click_row(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &NavigatorNodeId) {
    click_row(app, visual, id);
    let index = app.read_with(visual, |this, _| this.navigator.visible_index(id)).unwrap_or_else(|| panic!("{id:?} is a visible row"));
    let selector: &'static str = Box::leak(format!("sidebar-row-{index}").into_boxed_str());
    let bounds = visual.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is rendered"));
    diagram_double_click(visual, bounds.center());
}

fn warehouse_node(connection: &str) -> NodeRef {
    NodeRef { connection_id: connection.to_owned(), database: "warehouse".into() }
}

fn warehouse_link(publisher: &str, subscriber: &str, subscription: &str) -> LinkName {
    LinkName {
        publisher: NodeId { connection_id: publisher.to_owned(), database: "warehouse".into() },
        subscriber: NodeId { connection_id: subscriber.to_owned(), database: "warehouse".into() },
        subscription: subscription.to_owned(),
    }
}

fn save_mesh(db: &std::path::Path, id: &str, name: &str, nodes: Vec<NodeRef>) {
    let body = GroupBody {
        nodes,
        topology: Topology::FullMesh,
        pairs: Vec::new(),
    };
    engine_storage::replication::save(
        db,
        &engine_storage::replication::GroupRecord {
            id: id.into(),
            name: name.into(),
            family: ConnectionKind::Postgres.driver_id().to_owned(),
            body_json: body_json(None, &body),
            created_at: 1.0,
            updated_at: 1.0,
        },
    )
    .expect("the group saves");
}


/// A point on the rendered quadratic at its midpoint, in window coordinates. The
/// reciprocal lane adds 6px to the bow; `reverse` selects the opposing arc.
fn replication_arc_midpoint(
    visual: &mut gpui::VisualTestContext,
    first_selector: &'static str,
    second_selector: &'static str,
    reverse: bool,
) -> gpui::Point<gpui::Pixels> {
    let first = visual.debug_bounds(first_selector).expect("the first node").center();
    let second = visual.debug_bounds(second_selector).expect("the second node").center();
    let (x1, y1, x2, y2) = (f32::from(first.x), f32::from(first.y), f32::from(second.x), f32::from(second.y));
    let (dx, dy) = (x2 - x1, y2 - y1);
    let chord = dx.hypot(dy);
    let direction = if reverse { -1.0 } else { 1.0 };
    let offset = direction * (0.12 * chord + 6.0);
    gpui::point(
        gpui::px((x1 + x2) / 2.0 - dy / chord * offset),
        gpui::px((y1 + y2) / 2.0 + dx / chord * offset),
    )
}

#[gpui::test]
fn the_monitor_button_saves_a_health_task_for_the_saved_group(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    let dir = std::env::temp_dir().join(format!("tablex-monitor-ui-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    save_mesh(
        &db,
        "g1",
        "warehouse mesh",
        vec![warehouse_node(OA_PG), warehouse_node(&second_id.to_string())],
    );
    let first = health_node();
    let second_health = health_node();
    let states = vec![first.clone(), second_health.clone()];
    let (app, visual) = rig(cx, vec![first, second_health]);
    push_second(&app, visual, second_id);
    open_on_store(&app, visual, &db);
    app.update(visual, |this, _| this.tasks.db = Some(db.clone()));
    settle(visual);

    let groups = engine_storage::replication::list(&db).expect("the temp store reads");
    assert_eq!(groups.len(), 1);
    let cluster = NavigatorNodeId::cluster(&groups[0].id);
    let arms_before = app.read_with(visual, |this, _| this.tasks.timer_arms.len());
    oa_menu_on(&app, visual, &cluster, "cluster-menu-monitor");
    settle(visual);
    let tasks = engine_storage::tasks::list(&db).expect("the tasks store reads");
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    assert_eq!(tasks[0].kind, "replication_health");
    assert!(!tasks[0].connection_id.is_empty(), "the task names a connection");
    assert!(tasks[0].settings_json.contains("group_id"), "{}", tasks[0].settings_json);
    assert!(tasks[0].schedule_json.contains("every"), "{}", tasks[0].schedule_json);
    assert!(tasks[0].enabled);
    let loaded = app.read_with(visual, |this, _| {
        this.tasks.tasks.iter().map(|task| task.id().to_owned()).collect::<Vec<_>>()
    });
    assert_eq!(loaded, vec![tasks[0].id.clone()], "the normal save path reloads and arms the scheduler immediately");
    let (arms, next) = app.read_with(visual, |this, _| {
        let next = this.tasks.tasks.first().and_then(|task| this.task_next_run(task));
        (this.tasks.timer_arms.clone(), next)
    });
    assert!(arms.len() > arms_before, "saving the monitor rearms the existing scheduler");
    assert!(next.is_some(), "the five-minute schedule has a next wake");
    assert_eq!(arms.last().cloned(), Some(next), "the rearm uses the saved schedule's wake");

    // Start the scheduled task with one member failed. The healthy member is still read.
    let group_id = groups[0].id.clone();
    let task_id = tasks[0].id.clone();
    let second = second_id.to_string();
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    let reads_before: usize = states.iter().map(|state| state.lock().unwrap().statements.len()).sum();
    app.update(visual, |this, _| {
        if !this.sessions.is_connected(OA_PG) {
            let attempt = this.sessions.begin_connect(OA_PG).expect("the healthy member starts");
            assert!(this.sessions.finish_connect(OA_PG, attempt, Ok(())));
        }
        if this.sessions.is_connected(&second) {
            this.sessions.mark_lost_because(&second, "the member is down".into());
        } else if let Some(attempt) = this.sessions.begin_connect(&second) {
            assert!(this.sessions.finish_connect(&second, attempt, Err("the member is down".into())));
        }
        assert!(matches!(this.sessions.status(&second), crate::sessions::ConnectionStatus::Failed(_)));
        this.saved_connections.retain(|saved| saved.id.to_string() != second);
        this.connected_override = Some(std::sync::Arc::new(move |connection: &str| connection == OA_PG));
    });
    // The menu's opening check uses the real clock; put the scheduled run later so
    // it is also the latest health run in the shared app store.
    app.update(visual, |this, _| this.tasks.clock = Some(4_000_000_000));
    app.update(visual, |this, cx| this.start_task(&task_id, "schedule", cx)).expect("the task starts");
    wait_until(visual, "the scheduled partial health run and map refresh", |visual| {
        !engine_storage::tasks::runs(&db, &task_id).expect("the task history reads").is_empty()
            && view.read_with(visual, |view, _| {
                view.runs.get(&group_id).is_some_and(|run| run.outcome == "failed" && run.levels.len() == 1)
            })
    });
    let health_runs = engine_storage::replication::runs(&db, &group_id).expect("the group history reads");
    let scheduled = health_runs.iter().find(|run| run.started_by == "schedule").expect("the scheduled health run");
    assert_eq!(scheduled.outcome, "failed", "{health_runs:?}");
    assert!(scheduled.result_json.contains("Normal"), "{}", scheduled.result_json);
    let run = view.read_with(visual, |view, _| view.runs.get(&group_id).cloned().expect("the scheduled run reaches the map"));
    assert_eq!(run.outcome, "failed");
    assert_eq!(
        run.levels.get(&(OA_PG.to_string(), "warehouse".to_string())),
        Some(&crate::app::dashboard::replication::Level::Normal)
    );
    assert!(!run.levels.contains_key(&(second.clone(), "warehouse".to_string())));
    let (nodes, arcs) = view.read_with(visual, |view, _| {
        view.selected_health_colors_for_test().expect("the selected saved diagram")
    });
    for (id, color) in &nodes {
        let expected = if id.connection_id == OA_PG { theme::success() } else { theme::danger() };
        assert_eq!(*color, expected, "node {} keeps its scheduled health color", id.connection_id);
    }
    assert_eq!(arcs.len(), 2, "the two-node full mesh has two directed arcs");
    for (publisher, subscriber, color) in &arcs {
        let expected = if subscriber.connection_id == OA_PG { theme::success() } else { theme::danger() };
        assert_eq!(
            *color, expected,
            "arc {} -> {} follows its subscriber's scheduled health",
            publisher.connection_id, subscriber.connection_id
        );
    }
    let reads_after: usize = states.iter().map(|state| state.lock().unwrap().statements.len()).sum();
    assert!(reads_after > reads_before, "the healthy member was read after the other member failed");
    let notice = view.read_with(visual, |view, _| view.notice.clone());
    assert!(notice.as_deref().is_some_and(|text| text.contains("Monitoring") || text.contains("monitor")), "{notice:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

// ---- The central topology and its sidebar clusters ---------------------------------------

/// A healthy mesh node: every privilege read answers, no gaps.
fn mesh_node() -> NodeState {
    scripted(vec![
        (checks::IDENTITY_SQL, vec![row(&["warehouse", "db_owner", "PostgreSQL 16.4", "10.0.0.1", "5432"])]),
        (checks::CLUSTER_SQL, vec![row(&["111"])]),
        (checks::SUBSCRIPTIONS_SQL, vec![]),
        (checks::WORKERS_SQL, vec![]),
        (checks::ERRORS_SQL, vec![]),
        (checks::SLOTS_SQL, vec![]),
        (checks::PUBLICATIONS_SQL, vec![]),
        ("server_version_num", vec![row(&["160004"])]),
        ("pg_roles", vec![row(&["db_owner", "t", "f", "f", "f", "t", "t", "f", "-1", "infinity"])]),
        ("pg_has_role", vec![row(&["t"])]),
        ("has_database_privilege", vec![row(&["warehouse", "t"])]),
        ("SHOW wal_level", vec![row(&["logical"])]),
        ("has_table_privilege", vec![]),
        ("pg_get_userbyid", vec![]),
    ])
}

/// A healthy node for the sidebar cluster's Check now action.
fn health_node() -> NodeState {
    scripted(vec![
        (checks::IDENTITY_SQL, vec![row(&["warehouse", "db_owner", "PostgreSQL 16.4", "10.0.0.1", "5432"])]),
        (checks::CLUSTER_SQL, vec![row(&["111"])]),
        (checks::SUBSCRIPTIONS_SQL, vec![]),
        (checks::WORKERS_SQL, vec![]),
        (checks::ERRORS_SQL, vec![]),
        (checks::SLOTS_SQL, vec![]),
        (checks::PUBLICATIONS_SQL, vec![]),
    ])
}

#[gpui::test]
fn topology_node_padding_keeps_the_bullet_inside_with_a_long_name(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    let dir = std::env::temp_dir().join(format!("tablex-topology-padding-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    save_mesh(&db, "g1", "warehouse mesh", vec![warehouse_node(OA_PG), warehouse_node(&second_id.to_string())]);
    let (app, visual) = rig(cx, vec![health_node(), health_node()]);
    push_second(&app, visual, second_id);
    app.update(visual, |this, cx| {
        this.saved_connections.iter_mut().find(|saved| saved.matches_id(OA_PG)).unwrap().name =
            "pg1 admin · a very long connection name that must truncate inside the node".into();
        this.navigator.set_connections(this.saved_connections.clone());
        cx.notify();
    });
    open_on_store(&app, visual, &db);
    wait_until(visual, "the long-name node and its bullet", |visual| {
        visual.debug_bounds("replication-map-node-bullet-0").is_some()
    });

    let node = visual.debug_bounds("replication-map-node-0").expect("the node bounds");
    let content = visual.debug_bounds("replication-map-node-content-0").expect("the padded content bounds");
    let bullet = visual.debug_bounds("replication-map-node-bullet-0").expect("the status bullet bounds");
    let name = visual.debug_bounds("replication-map-node-name-0").expect("the name row bounds");
    let text = visual.debug_bounds("replication-map-node-name-text-0").expect("the name text bounds");
    let node_left = node.origin.x.as_f32();
    let node_right = node_left + node.size.width.as_f32();
    let content_right = content.origin.x.as_f32() + content.size.width.as_f32();
    let bullet_left = bullet.origin.x.as_f32();
    let bullet_right = bullet_left + bullet.size.width.as_f32();
    let name_left = name.origin.x.as_f32();
    let name_right = name_left + name.size.width.as_f32();
    let text_right = text.origin.x.as_f32() + text.size.width.as_f32();
    let tolerance = 0.05;

    assert!(content.origin.x.as_f32() >= node_left - tolerance && content_right <= node_right + tolerance, "padding does not widen the node: node={node:?}, content={content:?}");
    assert!(bullet_left >= node_left + 6.0 - tolerance, "the bullet keeps its left inset: node={node:?}, bullet={bullet:?}");
    assert!(bullet_right <= node_right - 6.0 + tolerance, "the bullet stays inside the right inset: node={node:?}, bullet={bullet:?}");
    assert!(name_left >= node_left + 6.0 - tolerance && name_right <= node_right - 6.0 + tolerance, "the long name row stays inside the padding: node={node:?}, name={name:?}");
    assert!(text_right <= name_right + tolerance, "the long text truncates inside its row: name={name:?}, text={text:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn the_central_page_maps_the_selected_cluster_and_checks_it_from_the_sidebar(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("tablex-map-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    let second_id = uuid::Uuid::new_v4();
    save_mesh(&db, "g1", "warehouse mesh", vec![warehouse_node(OA_PG), warehouse_node(&second_id.to_string())]);
    record_link_names(
        &db,
        "g1",
        vec![LinkName {
            publisher: NodeId { connection_id: OA_PG.into(), database: "warehouse".into() },
            subscriber: NodeId { connection_id: second_id.to_string(), database: "warehouse".into() },
            subscription: "sub_a".into(),
        }],
    )
    .unwrap();
    // A recorded warning and objects would have filled the old footer and tabs. The
    // saved page now keeps their colors on the map but none of those old controls.
    let result_json = serde_json::json!([
        {"connection_id": OA_PG, "database": "warehouse", "level": "Warn", "subscriptions": 1,
         "notes": ["subscription sub_a: the subscription is disabled"],
         "publications": [{"name": "shop_pub", "all_tables": true, "tables": null}],
         "subscription_list": [{"name": "sub_a", "enabled": false, "ongoing": false}]},
        {"connection_id": second_id.to_string(), "database": "warehouse", "level": "Normal", "subscriptions": 1, "notes": []},
    ])
    .to_string();
    engine_storage::replication::add_run(
        &db,
        &engine_storage::replication::GroupRun {
            id: 0,
            group_id: "g1".into(),
            kind: "health".into(),
            started_at: 1000.0,
            duration_ms: 5,
            outcome: "ok".into(),
            started_by: "manual".into(),
            result_json,
            message: "2 nodes checked, worst: warning".into(),
        },
    )
    .expect("the run records");
    let (app, visual) = rig(cx, vec![health_node(), health_node()]);
    push_second(&app, visual, second_id);
    open_on_store(&app, visual, &db);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    wait_until(visual, "the map boxes to render", |visual| visual.debug_bounds("replication-map-node-0").is_some());
    assert!(visual.debug_bounds("replication-map-node-1").is_some(), "the second node's box");
    assert!(visual.debug_bounds("replication-topology-content").is_some());
    assert!(visual.debug_bounds("replication-map-node-publication-0").is_some(), "the reported publication is inside the box");
    assert!(visual.debug_bounds("replication-map-node-publication-1").is_none(), "a node without a publication gets no blank row");
    let named_box = visual.debug_bounds("replication-map-node-0").expect("the named node box");
    assert_eq!(f32::from(named_box.size.height), 72.0, "the publication row adds its height");
    let title = visual.debug_bounds("replication-groups-title-bar").expect("the slim name bar");
    assert!(f32::from(title.size.height) < 64.0, "the saved name bar stays slim: {title:?}");
    for selector in [
        "replication-groups-row",
        "replication-map-status",
        "replication-map-check",
        "replication-map-monitor",
        "replication-box-tab-log",
        "replication-box-tab-listing",
        "replication-map-problems",
        "replication-objects",
        "replication-edit-topology",
        "replication-manual-editor",
        "replication-manual-add",
        "replication-manual-add-link",
    ] {
        assert!(visual.debug_bounds(selector).is_none(), "the saved page removed {selector}");
    }
    let cluster = NavigatorNodeId::cluster("g1");
    assert!(menu_has(&app, visual, &cluster, "cluster-menu-check"));
    assert!(menu_has(&app, visual, &cluster, "cluster-menu-monitor"));
    assert!(menu_has(&app, visual, &cluster, "cluster-menu-rename"));
    assert!(!menu_has(&app, visual, &cluster, "cluster-menu-edit"), "the saved cluster has no topology editor action");
    let connection = NavigatorNodeId::Connection { connection: OA_PG.into() };
    assert!(!menu_has(&app, visual, &connection, "connection-menu-replication-manual"), "the connection has no manual topology action");

    // Hover the forward arc at its rendered midpoint.
    let at = replication_arc_midpoint(visual, "replication-map-node-0", "replication-map-node-1", false);
    visual.simulate_mouse_move(at, None, Default::default());
    settle(visual);
    assert_eq!(view.read_with(visual, |view, _| view.map_hover.get()), Some(0), "the painted arc is hit");
    visual.simulate_mouse_move(at, None, Default::default());
    visual.executor().advance_clock(std::time::Duration::from_millis(700));
    settle(visual);
    assert!(visual.debug_bounds("replication-map-link-tooltip").is_some(), "the subscription tooltip is visible");
    visual.simulate_mouse_move(gpui::point(gpui::px(2.0), gpui::px(2.0)), None, Default::default());
    settle(visual);
    assert_eq!(view.read_with(visual, |view, _| view.map_hover.get()), None, "leaving the arc clears the hover");
    visual.executor().advance_clock(std::time::Duration::from_millis(700));
    settle(visual);
    assert!(visual.debug_bounds("replication-map-link-tooltip").is_none(), "the tooltip goes with the pointer");

    // Check now is a sidebar cluster action and records the same health run as before.
    oa_menu_on(&app, visual, &cluster, "cluster-menu-check");
    wait_until(visual, "the check to finish", |visual| view.read_with(visual, |view, _| view.busy.is_none()));
    settle(visual);
    let runs = engine_storage::replication::runs(&db, "g1").expect("the history reads");
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert_eq!(runs[0].outcome, "ok", "the newest run first: {runs:?}");
    assert_eq!(runs[0].started_by, "manual");
    assert!(runs[0].result_json.contains(OA_PG), "{}", runs[0].result_json);
    let unnamed_box = visual.debug_bounds("replication-map-node-0").expect("the unnamed node box");
    assert_eq!(f32::from(unnamed_box.size.height), 54.0, "an unnamed refresh reclaims the publication row's height");
    assert!(visual.debug_bounds("replication-map-node-publication-0").is_none(), "the unnamed refresh removes the label");
    assert!(visual.debug_bounds("replication-map-status").is_none(), "the fresh run still has no old footer");
    // Clicking a box still opens its connection.
    oa_click(visual, "replication-map-node-0");
    settle(visual);
    assert!(
        app.read_with(visual, |this, _| this.workspace.tabs().iter().any(|tab| tab.kind == TabKind::Dashboard && tab.connection_id == OA_PG)),
        "the node's connection opened"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn clicking_a_map_arrow_expands_the_sidebar_to_its_subscription(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    let second = second_id.to_string();
    let (a, b) = health_pair();
    let (app, visual) = rig(cx, vec![a, b]);
    push_second(&app, visual, second_id);
    app.update(visual, |this, _| this.navigator.set_connections(this.saved_connections.clone()));
    settle(visual);
    let dir = std::env::temp_dir().join(format!("tablex-arrow-reveal-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    save_mesh(&db, "g1", "warehouse mesh", vec![warehouse_node(OA_PG), warehouse_node(&second)]);
    record_link_names(
        &db,
        "g1",
        vec![warehouse_link(OA_PG, &second, "b_from_a"), warehouse_link(&second, OA_PG, "a_from_b")],
    )
    .unwrap();
    record_health_run(&db, "g1", OA_PG, &second, "a_from_b");
    open_on_store(&app, visual, &db);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    wait_until(visual, "the map boxes to render", |visual| visual.debug_bounds("replication-map-node-0").is_some());

    let cluster = NavigatorNodeId::cluster("g1");
    let first_member = NavigatorNodeId::cluster_member("g1", OA_PG, "warehouse");
    let first_publication = NavigatorNodeId::cluster_publication("g1", OA_PG, "warehouse", "cx_pub");
    let forward = NavigatorNodeId::cluster_link("g1", OA_PG, "warehouse", Some("cx_pub"), &second, "warehouse", "b_from_a");
    assert!(app.read_with(visual, |this, _| this.navigator.visible_index(&forward)).is_none(), "the sidebar flow starts unloaded");
    let at = replication_arc_midpoint(visual, "replication-map-node-0", "replication-map-node-1", false);
    visual.simulate_mouse_down(at, gpui::MouseButton::Left, Default::default());
    visual.simulate_mouse_up(at, gpui::MouseButton::Left, Default::default());
    settle(visual);
    wait_until(visual, "the forward arrow to reveal its subscription", |visual| {
        app.read_with(visual, |this, _| this.navigator.selected() == Some(&forward))
    });
    app.read_with(visual, |this, _| {
        let rows = this.navigator.visible_rows();
        for id in [&cluster, &first_member, &first_publication] {
            let row = rows.iter().find(|row| &row.id == id).expect("the ancestor is visible");
            assert!(row.expanded, "{id:?} is expanded");
        }
        assert!(rows.iter().any(|row| row.id == forward), "the subscription row is visible");
    });

    let second_member = NavigatorNodeId::cluster_member("g1", &second, "warehouse");
    let second_publication = NavigatorNodeId::cluster_publication("g1", &second, "warehouse", "cx_pub");
    let reverse = NavigatorNodeId::cluster_link("g1", &second, "warehouse", Some("cx_pub"), OA_PG, "warehouse", "a_from_b");
    let at = replication_arc_midpoint(visual, "replication-map-node-0", "replication-map-node-1", true);
    visual.simulate_mouse_move(at, None, Default::default());
    settle(visual);
    assert_eq!(view.read_with(visual, |view, _| view.map_hover.get()), Some(1), "the reverse arc is hit");
    visual.simulate_mouse_down(at, gpui::MouseButton::Left, Default::default());
    visual.simulate_mouse_up(at, gpui::MouseButton::Left, Default::default());
    settle(visual);
    wait_until(visual, "the reverse arrow to reveal its subscription", |visual| {
        app.read_with(visual, |this, _| this.navigator.selected() == Some(&reverse))
    });
    app.read_with(visual, |this, _| {
        let rows = this.navigator.visible_rows();
        for id in [&second_member, &second_publication] {
            let row = rows.iter().find(|row| &row.id == id).expect("the reverse ancestor is visible");
            assert!(row.expanded, "{id:?} is expanded");
        }
        assert!(rows.iter().any(|row| row.id == reverse), "the reverse subscription is visible");
        assert!(rows.iter().any(|row| row.id == forward), "the first reveal stays expanded");
    });
    assert!(app.read_with(visual, |this, _| this.workspace.active_tab().is_some_and(|tab| tab.kind == TabKind::ReplicationGroups)));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn the_toolbar_replication_button_opens_the_central_page(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("tablex-toolbar-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    let (app, visual) = rig(cx, vec![mesh_node()]);
    open_on_store(&app, visual, &db);
    // Close and reopen through the actual global toolbar button.
    app.update(visual, |this, _| {
        if let Some(tab) = this.workspace.tabs().iter().find(|tab| tab.kind == TabKind::ReplicationGroups).map(|tab| tab.id) {
            this.workspace.close_tab(tab);
        }
    });
    settle(visual);
    assert!(visual.debug_bounds("global-replication").is_some(), "the toolbar button is drawn");
    oa_click(visual, "global-replication");
    settle(visual);
    assert!(
        app.read_with(visual, |this, _| this.workspace.tabs().iter().any(|tab| tab.kind == TabKind::ReplicationGroups)),
        "the central page tab opened"
    );
    assert!(app.read_with(visual, |this, _| this.replication_groups.view.is_some()), "the page's view exists");
    assert!(visual.debug_bounds("replication-groups-view").is_some(), "the page is drawn");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn the_cluster_toolbar_menu_offers_creation_without_a_tree_root(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("tablex-cluster-toolbar-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    save_mesh(&db, "g1", "warehouse mesh", vec![warehouse_node(OA_PG)]);
    let (app, visual) = rig(cx, vec![mesh_node()]);
    app.update(visual, |this, _| this.replication_groups.db = Some(db.clone()));
    app.update(visual, |this, cx| this.reload_replication_clusters(cx));
    settle(visual);
    let cluster = NavigatorNodeId::cluster("g1");
    let row = app.read_with(visual, |this, _| {
        this.navigator.visible_rows().into_iter().find(|row| row.id == cluster).expect("the saved cluster is visible")
    });
    assert_eq!(row.depth, 0, "the cluster itself is a top-level row, with no Clusters root above it");
    assert!(visual.debug_bounds("sidebar-clusters").is_some(), "the toolbar icon is available");
    click_debug_button(visual, "sidebar-clusters");
    assert!(visual.debug_bounds("cluster-toolbar-new").is_some());
    assert!(visual.debug_bounds("cluster-toolbar-discover").is_none(), "discovery is not offered");
    visual.simulate_keystrokes("escape");
    settle(visual);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn one_connection_projects_into_its_directory_and_independent_cluster_members(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("tablex-projection-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    let second_id = uuid::Uuid::new_v4();
    save_mesh(&db, "g1", "first", vec![warehouse_node(OA_PG), warehouse_node(&second_id.to_string())]);
    save_mesh(&db, "g2", "second", vec![warehouse_node(OA_PG)]);
    let (app, visual) = rig(cx, vec![mesh_node()]);
    push_second(&app, visual, second_id);
    app.update(visual, |this, _| this.replication_groups.db = Some(db.clone()));
    app.update(visual, |this, cx| this.reload_replication_clusters(cx));
    settle(visual);
    let ordinary = NavigatorNodeId::Connection { connection: OA_PG.into() };
    let first = NavigatorNodeId::cluster("g1");
    let second = NavigatorNodeId::cluster("g2");
    let first_member = NavigatorNodeId::cluster_member("g1", OA_PG, "warehouse");
    let second_member = NavigatorNodeId::cluster_member("g2", OA_PG, "warehouse");
    assert_ne!(ordinary, first_member);
    assert_ne!(first_member, second_member);
    app.update(visual, |this, _| {
        this.navigator.toggle_expansion(&first);
        this.navigator.toggle_expansion(&second);
    });
    settle(visual);
    for id in [&ordinary, &first_member, &second_member] {
        assert!(app.read_with(visual, |this, _| this.navigator.visible_index(id)).is_some(), "{id:?} is visible");
    }
    // Expansion and selection are per cluster-member identity, not per connection.
    let outcome = app.update(visual, |this, _| this.navigator.toggle_expansion(&first_member));
    assert!(matches!(outcome.request, Some(LoadRequest::Replication { .. })));
    settle(visual);
    let rows = app.read_with(visual, |this, _| this.navigator.visible_rows());
    assert!(rows.iter().find(|row| row.id == first_member).is_some_and(|row| row.expanded));
    assert!(rows.iter().find(|row| row.id == second_member).is_some_and(|row| !row.expanded));
    app.update(visual, |this, _| {
        this.navigator.select_visible(&first_member, false, false);
    });
    assert_eq!(app.read_with(visual, |this, _| this.navigator.selected().cloned()), Some(first_member.clone()));
    app.update(visual, |this, _| {
        this.navigator.select_visible(&second_member, false, false);
    });
    assert_eq!(app.read_with(visual, |this, _| this.navigator.selected().cloned()), Some(second_member.clone()));
    assert!(app.read_with(visual, |this, _| this.navigator.visible_index(&ordinary)).is_some(), "the directory row remains");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn cluster_record_helpers_create_rename_add_and_remove_without_a_migration() {
    use crate::app::replication_group::clusters::{add_cluster_member_record, create_cluster_record, remove_cluster_member_record, rename_cluster_record};
    let dir = std::env::temp_dir().join(format!("tablex-cluster-records-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    let id = create_cluster_record(&db, "  shop mesh  ", Vec::new()).expect("the cluster creates");
    let read = |id: &str| {
        let record = engine_storage::replication::get(&db, id).expect("the store reads").expect("the record exists");
        Group::from_record(record).expect("the body parses")
    };
    let created = read(&id);
    assert_eq!(created.record.name, "shop mesh");
    assert_eq!(created.body.topology, Topology::Custom);
    assert!(created.body.nodes.is_empty());
    add_cluster_member_record(&db, &id, warehouse_node(OA_PG)).expect("the member adds");
    add_cluster_member_record(&db, &id, warehouse_node(OA_PG)).expect("the duplicate is idempotent");
    assert_eq!(read(&id).body.nodes.len(), 1);
    rename_cluster_record(&db, &id, "  renamed  ").expect("the cluster renames");
    assert_eq!(read(&id).record.name, "renamed");
    assert_eq!(read(&id).body.nodes.len(), 1, "renaming preserves membership");
    remove_cluster_member_record(&db, &id, OA_PG, "warehouse").expect("the member removes");
    assert!(read(&id).body.nodes.is_empty());
    assert!(rename_cluster_record(&db, &id, " ").is_err(), "an empty name is refused");
    assert!(add_cluster_member_record(&db, "missing", warehouse_node(OA_PG)).is_err());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn connection_drops_add_references_and_member_drops_move_between_clusters(cx: &mut TestAppContext) {
    use crate::app::replication_group::clusters::create_cluster_record;
    use super::super::navigator_ui::SidebarDrag;
    let dir = std::env::temp_dir().join(format!("tablex-cluster-drag-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    let first = create_cluster_record(&db, "first", Vec::new()).expect("the first cluster creates");
    let second = create_cluster_record(&db, "second", Vec::new()).expect("the second cluster creates");
    let second_id = uuid::Uuid::new_v4();
    let (app, visual) = rig(cx, vec![mesh_node()]);
    push_second(&app, visual, second_id);
    app.update(visual, |this, _| this.replication_groups.db = Some(db.clone()));
    app.update(visual, |this, cx| this.reload_replication_clusters(cx));
    settle(visual);
    let directory_before = app.read_with(visual, |this, _| this.navigator.preferences().connections.clone());
    let ordinary = NavigatorNodeId::Connection { connection: OA_PG.into() };
    let other = NavigatorNodeId::Connection { connection: second_id.to_string() };
    let target = NavigatorNodeId::cluster(&first);
    // A multi-drag copies references; it does not move the directory connections.
    let drag = SidebarDrag {
        id: ordinary.clone(),
        ids: Some(std::sync::Arc::from(vec![ordinary.clone(), other].into_boxed_slice())),
    };
    app.update(visual, |this, cx| this.drop_sidebar_drag(&drag, &target, cx));
    settle(visual);
    let body = |id: &str| {
        let record = engine_storage::replication::get(&db, id).expect("the store reads").expect("the record exists");
        Group::from_record(record).expect("the body parses").body
    };
    assert_eq!(body(&first).nodes.len(), 2);
    assert!(body(&first).nodes.iter().any(|node| node.connection_id == OA_PG));
    assert!(body(&first).nodes.iter().any(|node| node.connection_id == second_id.to_string()));
    assert_eq!(body(&first).topology, Topology::Custom, "grouping does not invent a full mesh");
    assert_eq!(app.read_with(visual, |this, _| this.navigator.preferences().connections.clone()), directory_before);
    // Re-adding the same identity is idempotent.
    let drag = SidebarDrag { id: ordinary.clone(), ids: None };
    app.update(visual, |this, cx| this.drop_sidebar_drag(&drag, &target, cx));
    assert_eq!(body(&first).nodes.len(), 2);
    // Moving a member adds to the target before removing the source reference.
    let member = NavigatorNodeId::cluster_member(&first, OA_PG, "warehouse");
    let second_target = NavigatorNodeId::cluster(&second);
    let drag = SidebarDrag { id: member.clone(), ids: None };
    app.update(visual, |this, cx| this.drop_sidebar_drag(&drag, &second_target, cx));
    settle(visual);
    assert_eq!(body(&first).nodes.len(), 1);
    assert_eq!(body(&first).nodes[0].connection_id, second_id.to_string());
    assert_eq!(body(&second).nodes.len(), 1);
    assert_eq!(body(&second).nodes[0].connection_id, OA_PG);
    assert_eq!(app.read_with(visual, |this, _| this.navigator.preferences().connections.clone()), directory_before);
    // A same-cluster drop is a true no-op, including the record's timestamp.
    let before = engine_storage::replication::get(&db, &second).expect("the store reads").expect("the record exists");
    let member = NavigatorNodeId::cluster_member(&second, OA_PG, "warehouse");
    let drag = SidebarDrag { id: member, ids: None };
    app.update(visual, |this, cx| this.drop_sidebar_drag(&drag, &second_target, cx));
    let after = engine_storage::replication::get(&db, &second).expect("the store reads").expect("the record exists");
    assert_eq!(after.body_json, before.body_json);
    assert_eq!(after.updated_at, before.updated_at);
    std::fs::remove_dir_all(&dir).unwrap();
}


// ---- Auto-open: a closed connection is opened for the replication reads ----------------

/// The scripted answers of one node for health and catalog fact reads alike.
fn auto_open_node(host: &str, port: &str, system: &str) -> NodeState {
    scripted(vec![
        (checks::IDENTITY_SQL, vec![row(&["warehouse", "db_owner", "PostgreSQL 16.4", host, port])]),
        (checks::CLUSTER_SQL, vec![row(&[system])]),
        (checks::SUBSCRIPTIONS_SQL, vec![]),
        (checks::WORKERS_SQL, vec![]),
        (checks::ERRORS_SQL, vec![]),
        (checks::SLOTS_SQL, vec![]),
        (checks::PUBLICATIONS_SQL, vec![]),
        ("server_version_num", vec![row(&["160004"])]),
        ("pg_roles", vec![row(&["db_owner", "t", "f", "f", "f", "t", "t", "f", "-1", "infinity"])]),
        ("pg_has_role", vec![row(&["t"])]),
        ("has_database_privilege", vec![row(&["warehouse", "t"])]),
        ("SHOW wal_level", vec![row(&["logical"])]),
        ("has_table_privilege", vec![]),
        ("pg_get_userbyid", vec![]),
    ])
}

/// Two nodes that answer health reads as a bidirectional mesh.
fn health_pair() -> (NodeState, NodeState) {
    let a = auto_open_node("10.0.0.1", "5432", "111");
    set_answer(&a, checks::SUBSCRIPTIONS_SQL, vec![checks::subscription_fixture("a_from_b", true, Some("none"), "a_slot", Some(false), &["cx_pub"])]);
    set_answer(&a, checks::WORKERS_SQL, vec![row(&["a_from_b", "42", "0/1", "0/1"])]);
    set_answer(&a, checks::PUBLICATIONS_SQL, vec![row(&["cx_pub", "t", "0"])]);
    let b = auto_open_node("10.0.0.2", "5433", "222");
    set_answer(&b, checks::SUBSCRIPTIONS_SQL, vec![checks::subscription_fixture("b_from_a", true, Some("none"), "b_slot", Some(false), &["cx_pub"])]);
    set_answer(&b, checks::WORKERS_SQL, vec![row(&["b_from_a", "42", "0/1", "0/1"])]);
    set_answer(&b, checks::PUBLICATIONS_SQL, vec![row(&["cx_pub", "t", "0"])]);
    (a, b)
}

/// Records the object names returned by the `health_pair` fixtures.
fn record_health_run(db: &std::path::Path, group: &str, first: &str, second: &str, first_subscription: &str) {
    let result_json = serde_json::json!([
        {
            "connection_id": first,
            "database": "warehouse",
            "level": "Normal",
            "subscriptions": 1,
            "notes": [],
            "publications": [{"name": "cx_pub", "all_tables": true, "tables": null}],
            "subscription_list": [{"name": first_subscription, "enabled": true, "ongoing": true}]
        },
        {
            "connection_id": second,
            "database": "warehouse",
            "level": "Normal",
            "subscriptions": 1,
            "notes": [],
            "publications": [{"name": "cx_pub", "all_tables": true, "tables": null}],
            "subscription_list": [{"name": "b_from_a", "enabled": true, "ongoing": true}]
        }
    ])
    .to_string();
    engine_storage::replication::add_run(
        db,
        &engine_storage::replication::GroupRun {
            id: 0,
            group_id: group.into(),
            kind: "health".into(),
            started_at: 1000.0,
            duration_ms: 1,
            outcome: "ok".into(),
            started_by: "manual".into(),
            result_json,
            message: "2 nodes checked, worst: ok".into(),
        },
    )
    .expect("the health history records");
}

fn set_answer(node: &NodeState, needle: &'static str, rows: TextRows) {
    let mut state = node.lock().unwrap();
    let answer = state.answers.iter_mut().find(|(candidate, _)| *candidate == needle).expect("the scripted read exists");
    answer.1 = Ok(rows);
}

/// The test double that decides whether every connection reads as open.
fn set_connected(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, connected: bool) {
    app.update(visual, |this, _| {
        this.connected_override = Some(std::sync::Arc::new(move |_| connected));
    });
}

/// A second saved connection, pushed like the other tests push it.
fn push_second(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, second_id: uuid::Uuid) {
    app.update(visual, |this, cx| {
        this.saved_connections.push(SavedConnection {
            id: second_id,
            name: "Second fixture".into(),
            uri: "postgres://db_owner@127.0.0.1:5433/warehouse".into(),
            kind: ConnectionKind::Postgres,
            save_password: false,
            is_pinned: false,
            disabled: false,
            ssh_tunnel: false,
            preset: tested_preset(),
        });
        cx.notify();
    });
    settle(visual);
}

fn push_third(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, third_id: uuid::Uuid) {
    app.update(visual, |this, cx| {
        this.saved_connections.push(SavedConnection {
            id: third_id,
            name: "Third fixture".into(),
            uri: "postgres://db_owner@127.0.0.1:5434/warehouse".into(),
            kind: ConnectionKind::Postgres,
            save_password: false,
            is_pinned: false,
            disabled: false,
            ssh_tunnel: false,
            preset: tested_preset(),
        });
        cx.notify();
    });
    settle(visual);
}

#[gpui::test]
fn check_now_from_a_sidebar_cluster_waits_for_closed_members(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    let (app, visual) = rig(cx, vec![health_node(), health_node()]);
    push_second(&app, visual, second_id);
    let dir = std::env::temp_dir().join(format!("tablex-auto-open-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    save_mesh(&db, "g1", "warehouse mesh", vec![warehouse_node(OA_PG), warehouse_node(&second_id.to_string())]);
    open_on_store(&app, visual, &db);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    // The connected test double records what Check now asks for and answers closed.
    let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let asked2 = std::sync::Arc::clone(&asked);
    app.update(visual, |this, _| {
        this.connected_override = Some(std::sync::Arc::new(move |connection: &str| {
            asked2.lock().unwrap().push(connection.to_string());
            false
        }));
    });
    let cluster = NavigatorNodeId::cluster("g1");
    click_row(&app, visual, &cluster);
    assert_eq!(view.read_with(visual, |view, _| view.selected.clone()), Some("g1".into()), "the sidebar row selects the cluster");
    oa_menu_on(&app, visual, &cluster, "cluster-menu-check");
    {
        let asked = asked.lock().unwrap();
        assert!(asked.iter().any(|connection| connection == OA_PG), "the first member was opened: {asked:?}");
        assert!(asked.iter().any(|connection| connection == &second_id.to_string()), "the second member was opened: {asked:?}");
    }
    assert!(view.read_with(visual, |view, _| view.pending.is_some()), "the check waits");
    assert!(view.read_with(visual, |view, _| view.runs.is_empty()), "nothing read while closed");
    // Both answer: the deferred run goes through and lands in the cluster's history.
    set_connected(&app, visual, true);
    app.update(visual, |this, cx| this.replication_connection_came_up(OA_PG, cx));
    app.update(visual, |this, cx| this.replication_connection_came_up(&second_id.to_string(), cx));
    settle(visual);
    wait_until(visual, "the deferred check", |visual| view.read_with(visual, |view, _| view.runs.contains_key("g1")));
    assert!(view.read_with(visual, |view, _| view.pending.is_none()));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn check_now_records_the_healthy_members_when_one_connection_fails(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    let healthy = health_node();
    let healthy_state = healthy.clone();
    let (app, visual) = rig(cx, vec![healthy, health_node()]);
    push_second(&app, visual, second_id);
    let dir = std::env::temp_dir().join(format!("tablex-partial-health-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    save_mesh(&db, "g1", "warehouse mesh", vec![warehouse_node(OA_PG), warehouse_node(&second_id.to_string())]);
    open_on_store(&app, visual, &db);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    app.update(visual, |this, _| {
        this.connected_override = Some(std::sync::Arc::new(move |connection: &str| connection == OA_PG));
    });
    let cluster = NavigatorNodeId::cluster("g1");
    click_row(&app, visual, &cluster);
    oa_menu_on(&app, visual, &cluster, "cluster-menu-check");
    wait_until(visual, "the health check to wait for the closed member", |visual| {
        view.read_with(visual, |view, _| view.pending.is_some())
    });
    app.update(visual, |this, cx| this.replication_connect_failed(&second_id.to_string(), "the server refused the password", cx));
    wait_until(visual, "the partial health run to be recorded", |visual| {
        view.read_with(visual, |view, _| view.runs.contains_key("g1"))
    });
    assert!(view.read_with(visual, |view, _| view.pending.is_none()), "the failed member no longer blocks the run");
    assert!(!healthy_state.lock().unwrap().statements.is_empty(), "the healthy member was still checked");
    let run = view.read_with(visual, |view, _| view.runs.get("g1").cloned().expect("the fresh run"));
    assert_eq!(run.outcome, "failed");
    assert_eq!(run.levels.get(&(OA_PG.to_string(), "warehouse".to_string())), Some(&crate::app::dashboard::replication::Level::Normal));
    assert!(!run.levels.contains_key(&(second_id.to_string(), "warehouse".to_string())), "the unread member has no healthy result");
    let stored = engine_storage::replication::runs(&db, "g1").expect("the history reads");
    assert!(stored[0].message.contains("the server refused the password"), "{}", stored[0].message);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn single_connection_deletion_cleans_cluster_membership_and_monitor_tasks(cx: &mut TestAppContext) {
    let (app, visual) = rig(cx, vec![mesh_node(), mesh_node()]);
    let add_connection = |name: &str, port: u16| {
        let id = uuid::Uuid::new_v4();
        let mut form = crate::connection_form::ConnectionFormState {
            id: Some(id),
            name: name.into(),
            kind: ConnectionKind::Postgres,
            uri: format!("postgres://db_owner@127.0.0.1:{port}/warehouse"),
            use_uri: true,
            save_password: false,
            ..Default::default()
        };
        form.parse_uri_fields();
        let record = form.to_record(1.0, None).expect("the connection record");
        engine_storage::connection::upsert_connection(&record).expect("the temporary connection saves");
        id.to_string()
    };
    let first = add_connection("delete cleanup first", 55441);
    let second = add_connection("delete cleanup second", 55442);
    app.update(visual, |this, cx| this.refresh_saved_connections(cx));
    settle(visual);
    let dir = std::env::temp_dir().join(format!("tablex-single-delete-cleanup-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    save_mesh(&db, "g1", "remaining", vec![warehouse_node(&first), warehouse_node(&second)]);
    engine_storage::tasks::save(
        &db,
        &engine_storage::tasks::TaskRecord {
            id: "monitor".into(),
            name: "monitor".into(),
            kind: "replication_health".into(),
            connection_id: first.clone(),
            settings_json: r#"{"group_id":"g1"}"#.into(),
            schedule_json: "{}".into(),
            enabled: true,
            run_missed: false,
            notify_success: false,
            created_at: 1.0,
            updated_at: 1.0,
        },
    )
    .unwrap();
    app.update(visual, |this, _| this.tasks.db = Some(db.clone()));
    open_on_store(&app, visual, &db);

    app.update(visual, |this, cx| {
        this.scenario_ui.service = None;
        this.delete_connection(&first, cx).expect("the connection deletes");
    });
    settle(visual);

    let record = engine_storage::replication::get(&db, "g1").unwrap().unwrap();
    assert_eq!(Group::from_record(record).unwrap().body.nodes, vec![warehouse_node(&second)]);
    let task = engine_storage::tasks::get(&db, "monitor").unwrap().unwrap();
    assert_eq!(task.connection_id, second, "the monitor no longer names the deleted connection");
    assert!(app.read_with(visual, |this, _| {
        this.navigator.cluster("g1").is_some_and(|cluster| {
            cluster.members.len() == 1 && cluster.members[0].connection_id == second
        })
    }));
    assert!(engine_storage::connection::get_connection(&first.to_uppercase()).unwrap().is_none());
    engine_storage::connection::delete_connection(&crate::connections::storage_connection_id(&second)).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn batch_connection_deletion_cleans_cluster_membership_and_monitor_tasks(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    let second = second_id.to_string();
    let (app, visual) = rig(cx, vec![mesh_node(), mesh_node()]);
    push_second(&app, visual, second_id);
    let dir = std::env::temp_dir().join(format!("tablex-delete-cleanup-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    save_mesh(&db, "g1", "remaining", vec![warehouse_node(OA_PG), warehouse_node(&second)]);
    save_mesh(&db, "g2", "empty", vec![warehouse_node(OA_PG)]);
    let task = |id: &str, kind: &str, group_id: &str, connection_id: &str| engine_storage::tasks::TaskRecord {
        id: id.into(),
        name: id.into(),
        kind: kind.into(),
        connection_id: connection_id.into(),
        settings_json: format!(r#"{{"group_id":"{group_id}"}}"#),
        schedule_json: "{}".into(),
        enabled: true,
        run_missed: false,
        notify_success: false,
        created_at: 1.0,
        updated_at: 1.0,
    };
    engine_storage::tasks::save(&db, &task("keep", "replication_health", "g1", OA_PG)).unwrap();
    engine_storage::tasks::save(&db, &task("remove", "replication_health", "g2", OA_PG)).unwrap();
    engine_storage::tasks::save(&db, &task("unrelated", "run_script", "", OA_PG)).unwrap();
    app.update(visual, |this, _| this.tasks.db = Some(db.clone()));
    open_on_store(&app, visual, &db);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));

    app.update(visual, |this, cx| this.apply_deleted_connections_after_commit(&[OA_PG.to_owned()], Vec::new(), cx));
    settle(visual);

    let remaining = engine_storage::replication::get(&db, "g1").unwrap().unwrap();
    let remaining = Group::from_record(remaining).unwrap();
    assert_eq!(remaining.body.nodes, vec![warehouse_node(&second)]);
    let empty = engine_storage::replication::get(&db, "g2").unwrap().expect("the named empty cluster remains");
    assert!(Group::from_record(empty).unwrap().body.nodes.is_empty());
    let tasks = engine_storage::tasks::list(&db).unwrap();
    assert_eq!(tasks.iter().map(|task| task.id.as_str()).collect::<Vec<_>>(), ["keep", "unrelated"]);
    assert_eq!(tasks[0].connection_id, second, "the monitor follows the remaining member");
    assert!(app.read_with(visual, |this, _| this.navigator.cluster("g2").is_some_and(|cluster| cluster.members.is_empty())));
    assert!(view.read_with(visual, |view, _| {
        view.rows.iter().find(|row| row.id == "g2").is_some_and(|row| row.body.nodes.is_empty())
    }), "the central page reloaded the cleaned membership");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn deleting_a_member_reconciles_a_waiting_health_check(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    let second = second_id.to_string();
    let (app, visual) = rig(cx, vec![health_node(), health_node()]);
    push_second(&app, visual, second_id);
    let dir = std::env::temp_dir().join(format!("tablex-delete-health-wait-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    save_mesh(&db, "g1", "warehouse mesh", vec![warehouse_node(OA_PG), warehouse_node(&second)]);
    open_on_store(&app, visual, &db);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    let healthy = OA_PG.to_string();
    app.update(visual, |this, _| {
        this.connected_override = Some(std::sync::Arc::new(move |connection: &str| connection == healthy));
    });
    let cluster = NavigatorNodeId::cluster("g1");
    click_row(&app, visual, &cluster);
    oa_menu_on(&app, visual, &cluster, "cluster-menu-check");
    wait_until(visual, "the health check waits for the closed member", |visual| {
        view.read_with(visual, |view, _| {
            view.pending.as_ref().is_some_and(|(_, waiting)| waiting.contains(&second))
        })
    });

    app.update(visual, |this, cx| {
        this.apply_deleted_connections_after_commit(&[second.clone()], Vec::new(), cx)
    });
    wait_until(visual, "the cleaned health check resumes without the deleted member", |visual| {
        view.read_with(visual, |view, _| {
            view.pending.is_none()
                && view.runs.get("g1").is_some_and(|run| {
                    run.levels.contains_key(&(OA_PG.to_string(), "warehouse".to_string()))
                        && !run.levels.contains_key(&(second.clone(), "warehouse".to_string()))
                })
        })
    });
    let record = engine_storage::replication::get(&db, "g1").unwrap().unwrap();
    assert_eq!(Group::from_record(record).unwrap().body.nodes, vec![warehouse_node(OA_PG)]);
    assert!(view.read_with(visual, |view, _| {
        view.targets.iter().all(|target| target.connection_id != second)
            && view.health_failures.keys().all(|connection| connection != &second)
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn deleting_a_member_reconciles_a_waiting_discovery_assignment(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    let second = second_id.to_string();
    let seed = with_discovery(
        scripted(Vec::new()),
        NodeSnapshot {
            node: NodeId { connection_id: OA_PG.to_string(), database: "warehouse".to_string() },
            subscriptions: vec![SubSnapshot {
                name: "sub_second".to_string(),
                enabled: true,
                slot_name: Some("sub_second".to_string()),
                publications: Vec::new(),
                upstream: Some(Conninfo {
                    host: Some("127.0.0.1".to_string()),
                    port: Some(5433),
                    dbname: Some("warehouse".to_string()),
                    user: Some("db_owner".to_string()),
                }),
                upstream_error: None,
            }],
            ..Default::default()
        },
    );
    let second_node = with_discovery(
        scripted(Vec::new()),
        NodeSnapshot {
            node: NodeId { connection_id: second.clone(), database: "warehouse".to_string() },
            ..Default::default()
        },
    );
    let (app, visual, _) = rig_counted(cx, vec![seed, second_node.clone()]);
    push_second(&app, visual, second_id);
    let dir = std::env::temp_dir().join(format!("tablex-delete-discovery-wait-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    open_on_store(&app, visual, &db);
    set_connected(&app, visual, true);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    let connection = NavigatorNodeId::Connection { connection: OA_PG.into() };
    oa_menu_on(&app, visual, &connection, "connection-menu-replication");
    wait_until(visual, "the discovery seed read", |visual| {
        view.read_with(visual, |view, _| {
            view.live.as_ref().is_some_and(|live| live.scan.nodes[0].snapshot.is_some())
        })
    });
    let closed = second.clone();
    app.update(visual, |this, _| {
        this.connected_override = Some(std::sync::Arc::new(move |connection: &str| connection != closed));
    });
    view.update(visual, |view, cx| view.bind_remote_for_test("remote-0", &second, cx));
    settle(visual);
    assert!(view.read_with(visual, |view, _| view.scan_pending.is_some()));
    assert_eq!(view.read_with(visual, |view, _| view.live.as_ref().unwrap().assignment.clone()), Some("remote-0".into()));

    app.update(visual, |this, cx| {
        this.apply_deleted_connections_after_commit(&[second.clone()], Vec::new(), cx)
    });
    wait_until(visual, "the deleted discovery assignment is cleared", |visual| {
        view.read_with(visual, |view, _| {
            view.scan_pending.is_none()
                && view.live.as_ref().is_some_and(|live| {
                    live.assignment.is_none()
                        && live.scan.node("remote-0").is_some_and(|node| node.binding.is_none())
                })
        })
    });
    settle(visual);
    assert!(view.read_with(visual, |view, _| {
        view.targets.iter().all(|target| target.connection_id != second)
    }));
    assert!(app.read_with(visual, |this, _| {
        this.navigator.cluster(DISCOVERY_DRAFT_ID).is_some_and(|cluster| {
            cluster.members.iter().all(|member| member.connection_id != second)
        })
    }));
    assert!(second_node.lock().unwrap().discovery_requests.is_empty(), "the deleted connection is never read");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn deleting_a_member_cancels_and_restarts_an_active_monitor(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    let second = second_id.to_string();
    let (app, visual) = rig(cx, vec![health_node(), health_node()]);
    push_second(&app, visual, second_id);
    let dir = std::env::temp_dir().join(format!("tablex-delete-active-monitor-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    save_mesh(&db, "g1", "warehouse mesh", vec![warehouse_node(OA_PG), warehouse_node(&second)]);
    engine_storage::tasks::save(
        &db,
        &engine_storage::tasks::TaskRecord {
            id: "monitor".into(),
            name: "monitor".into(),
            kind: "replication_health".into(),
            connection_id: second.clone(),
            settings_json: r#"{"group_id":"g1"}"#.into(),
            schedule_json: "{}".into(),
            enabled: true,
            run_missed: false,
            notify_success: false,
            created_at: 1.0,
            updated_at: 1.0,
        },
    )
    .unwrap();
    app.update(visual, |this, _| {
        this.tasks.db = Some(db.clone());
        this.tasks_reload();
    });
    open_on_store(&app, visual, &db);
    app.update(visual, |this, _| {
        // Keep the second session in Connecting. The normal ensure-connected path
        // sees that attempt already exists and does not start a real driver.
        this.scenario_ui.service = None;
        this.connected_override = Some(std::sync::Arc::new(move |connection: &str| connection == OA_PG));
        if !this.sessions.is_connected(OA_PG) {
            let attempt = this.sessions.begin_connect(OA_PG).expect("the healthy member starts");
            assert!(this.sessions.finish_connect(OA_PG, attempt, Ok(())));
        }
        if matches!(this.sessions.status(&second), crate::sessions::ConnectionStatus::Disconnected) {
            this.sessions.begin_connect(&second).expect("the deleted member stays connecting");
        }
    });
    app.update(visual, |this, cx| this.start_task("monitor", "schedule", cx)).expect("the monitor starts");
    assert!(app.read_with(visual, |this, _| this.tasks.running.contains_key("monitor")));
    assert!(engine_storage::tasks::runs(&db, "monitor").unwrap().is_empty(), "the old run is still waiting");

    app.update(visual, |this, cx| {
        this.saved_connections.retain(|saved| saved.id.to_string() != second);
        this.disconnect_connection(&second, cx);
        let deleted = std::collections::HashSet::from([second.clone()]);
        this.cleanup_deleted_replication_connections(&deleted, cx).expect("the live cleanup succeeds");
    });
    wait_until(visual, "the cleaned monitor restarts and finishes", |_visual| {
        engine_storage::tasks::runs(&db, "monitor")
            .expect("the task history reads")
            .iter()
            .any(|run| run.outcome == "ok")
    });
    let runs = engine_storage::tasks::runs(&db, "monitor").unwrap();
    assert!(runs.iter().any(|run| run.outcome == "cancelled"), "the old wait is cancelled: {runs:?}");
    assert!(runs.iter().any(|run| run.outcome == "ok" && run.started_by == "schedule"), "the cleaned monitor runs: {runs:?}");
    let task = engine_storage::tasks::get(&db, "monitor").unwrap().unwrap();
    assert_eq!(task.connection_id, OA_PG);
    let health_runs = engine_storage::replication::runs(&db, "g1").unwrap();
    let successful = health_runs.iter().find(|run| run.outcome == "ok").expect("the cleaned health run");
    assert!(successful.result_json.contains(OA_PG), "{}", successful.result_json);
    assert!(!successful.result_json.contains(&second), "{}", successful.result_json);
    assert!(!app.read_with(visual, |this, _| this.tasks.running.contains_key("monitor")));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn a_cluster_is_deleted_from_its_sidebar_menu_after_confirmation(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    let (app, visual) = rig(cx, vec![mesh_node()]);
    push_second(&app, visual, second_id);
    let dir = std::env::temp_dir().join(format!("tablex-group-delete-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    save_mesh(&db, "g1", "warehouse mesh", vec![warehouse_node(OA_PG), warehouse_node(&second_id.to_string())]);
    app.update(visual, |this, _| this.tasks.db = Some(db.clone()));
    for (id, kind, settings) in [
        ("monitor", "replication_health", r#"{"group_id":"g1"}"#),
        ("unrelated", "run_script", "{}"),
    ] {
        engine_storage::tasks::save(
            &db,
            &engine_storage::tasks::TaskRecord {
                id: id.into(),
                name: id.into(),
                kind: kind.into(),
                connection_id: OA_PG.into(),
                settings_json: settings.into(),
                schedule_json: "{}".into(),
                enabled: true,
                run_missed: false,
                notify_success: false,
                created_at: 1.0,
                updated_at: 1.0,
            },
        )
        .unwrap();
    }
    open_on_store(&app, visual, &db);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    let cluster = NavigatorNodeId::cluster("g1");
    click_row(&app, visual, &cluster);
    assert_eq!(view.read_with(visual, |view, _| view.selected.clone()), Some("g1".into()));
    // Delete asks first; Escape cancels and keeps both the record and its projection.
    oa_menu_on(&app, visual, &cluster, "cluster-menu-delete");
    assert_eq!(engine_storage::replication::list(&db).expect("the store reads").len(), 1, "nothing deleted before the confirmation");
    visual.simulate_keystrokes("escape");
    settle(visual);
    assert_eq!(engine_storage::replication::list(&db).expect("the store reads").len(), 1, "cancel kept the cluster");
    assert!(engine_storage::tasks::get(&db, "monitor").unwrap().is_some(), "cancel kept the monitor");
    assert!(app.read_with(visual, |this, _| this.navigator.cluster("g1").is_some()));
    // Confirming deletes the record and clears the central selection and sidebar row.
    oa_menu_on(&app, visual, &cluster, "cluster-menu-delete");
    visual.simulate_keystrokes("enter");
    settle(visual);
    assert!(engine_storage::replication::list(&db).expect("the store reads").is_empty(), "the cluster is deleted");
    assert!(engine_storage::tasks::get(&db, "monitor").unwrap().is_none(), "the cluster's monitor is deleted");
    assert!(engine_storage::tasks::get(&db, "unrelated").unwrap().is_some(), "an unrelated task is preserved");
    assert!(view.read_with(visual, |view, _| view.rows.is_empty()), "the central rows are empty");
    assert!(view.read_with(visual, |view, _| view.selected.is_none()), "the selection is cleared");
    assert!(app.read_with(visual, |this, _| this.navigator.cluster("g1").is_none()), "the sidebar projection is cleared");
    assert!(app.read_with(visual, |this, _| this.navigator.visible_index(&cluster)).is_none());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_health_adapter_requests_the_nodes_database() {
    let state = health_node();
    let mut session = FakeSession(state.clone());
    let health = checks::node_health_of(&mut session, "warehouse").expect("the scripted health read");
    assert_eq!(health.identity.database, "warehouse");
    assert_eq!(state.lock().unwrap().health_databases, vec!["warehouse".to_string()]);
}

/// The health adapter reads the node health through the driver's `replication.health`
/// export on a real connection (set TABLEX_TEST_PG_URI, for example the
/// replication-mesh pg2). Ignored like the other dylib tests.
#[test]
#[ignore]
fn the_health_adapter_calls_the_driver_export() {
    use crate::app::accounts::DriverCatalog;
    use crate::app::replication_group::checks::node_health_from_driver;

    let uri = std::env::var("TABLEX_TEST_PG_URI").expect("set TABLEX_TEST_PG_URI (for example the replication-mesh pg2)");
    let path = crate::sql_ddl::live::dylib("dbengine-postgres", "dbengine_postgres", &["abi-v2"]);
    let handle = engine_driver_host::DriverLoader.load(&path).expect("load the PostgreSQL driver");
    let session = handle.connect(&serde_json::json!({ "uri": uri }).to_string()).expect("connect");
    let catalog = DriverCatalog::of_session_on(session, handle);
    let reply = catalog
        .replication_health_on("", None)
        .expect("the driver advertises replication.health")
        .expect("the health reads");
    let health = node_health_from_driver(reply).expect("the reply parses");
    assert!(!health.identity.database.is_empty(), "the identity comes from the server: {health:?}");
    assert!(health.identity.version.contains("PostgreSQL"), "{health:?}");
    println!("{health:?}");
}

#[gpui::test]
fn the_replication_flow_placeholder_does_not_clear_surviving_rows_on_reload(cx: &mut TestAppContext) {
    use crate::app::replication_group::clusters::create_cluster_record;
    use crate::navigator::{ClusterMember, ReplicationFlow, ReplicationObjects, ReplicationPublication, ReplicationPeer};

    let dir = std::env::temp_dir().join(format!("tablex-flow-reload-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    let cluster_id = create_cluster_record(&db, "shop", vec![warehouse_node(OA_PG)]).expect("the cluster creates");
    let (app, visual) = rig(cx, vec![scripted(Vec::new())]);
    app.update(visual, |this, _| this.replication_groups.db = Some(db.clone()));
    app.update(visual, |this, cx| this.reload_replication_clusters(cx));
    let cluster = NavigatorNodeId::cluster(&cluster_id);
    let member_id = NavigatorNodeId::cluster_member(&cluster_id, OA_PG, "warehouse");
    app.update(visual, |this, _| {
        this.navigator.toggle_expansion(&cluster);
    });
    let request = app.update(visual, |this, _| this.navigator.toggle_expansion(&member_id)).request.expect("the member requests its flow");
    let publication_id = NavigatorNodeId::cluster_publication(&cluster_id, OA_PG, "warehouse", "cx_pub");
    let link_id = NavigatorNodeId::cluster_link(&cluster_id, OA_PG, "warehouse", Some("cx_pub"), "pg2", "warehouse", "sub_a");
    let flow = |detail: &str| {
        let member = ClusterMember { connection_id: OA_PG.to_owned(), database: "warehouse".to_owned() };
        let peer = ReplicationPeer {
            connection_id: "pg2".to_owned(),
            database: "warehouse".to_owned(),
            link_id: "sub_a".to_owned(),
            label: "pg2 admin · sub_a".to_owned(),
            detail: detail.to_owned(),
            suggested_publication: None,
            unknown_relation: false,
        };
        let objects = ReplicationObjects {
            publications: vec![ReplicationPublication { name: "cx_pub".to_owned(), detail: String::new(), peers: vec![peer] }],
            peers: Vec::new(),
            notes: Vec::new(),
        };
        ReplicationFlow::from([((member.connection_id, member.database), objects)])
    };
    let apply = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, request: &crate::navigator::LoadRequest, flow: ReplicationFlow| {
        let generation = app.read_with(visual, |this, _| this.navigator.load_generation(request).expect("the load generation"));
        app.update(visual, |this, cx| {
            this.apply_navigator_load(request, generation, Ok(Vec::new()), cx);
            this.navigator.apply_replication_flow(request, generation, flow);
            this.navigator_ui.generation = this.navigator.generation();
        });
    };
    apply(&app, visual, &request, flow("before"));
    app.update(visual, |this, _| {
        this.navigator.toggle_expansion(&publication_id);
        assert!(this.navigator.select_visible(&link_id, false, false));
    });

    let request = app.update(visual, |this, _| this.navigator.reload_children(&member_id)).expect("the loaded member reloads");
    apply(&app, visual, &request, flow("after"));
    app.read_with(visual, |this, _| {
        let rows = this.navigator.visible_rows();
        assert!(rows.iter().find(|row| row.id == publication_id).is_some_and(|row| row.expanded));
        assert_eq!(this.navigator.selected(), Some(&link_id));
        assert_eq!(this.navigator.table_item(&link_id).map(|item| item.detail.as_str()), Some("after"));
    });
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn double_clicking_a_cluster_checks_health_and_refreshes_sidebar_objects_without_expanding_members(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    let second = second_id.to_string();
    let publisher = auto_open_node("10.0.0.1", "5432", "111");
    set_answer(&publisher, checks::PUBLICATIONS_SQL, vec![row(&["cx_pub", "t", "0"])]);
    let subscriber = auto_open_node("10.0.0.2", "5432", "222");
    set_answer(&subscriber, checks::SUBSCRIPTIONS_SQL, vec![checks::subscription_fixture("sub_a", true, Some("none"), "slot_a", Some(false), &["cx_pub"])]);
    set_answer(&subscriber, checks::WORKERS_SQL, vec![row(&["sub_a", "42", "0/1", "0/1"])]);
    // Check now and the following sidebar projection each read health once.
    let (app, visual) = rig(cx, vec![publisher.clone(), subscriber.clone(), publisher, subscriber]);
    push_second(&app, visual, second_id);
    let dir = std::env::temp_dir().join(format!("tablex-open-refresh-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    save_mesh(&db, "g1", "warehouse mesh", vec![warehouse_node(OA_PG), warehouse_node(&second)]);
    record_link_names(&db, "g1", vec![warehouse_link(OA_PG, &second, "sub_a")]).unwrap();
    open_on_store(&app, visual, &db);
    set_connected(&app, visual, true);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    let cluster = NavigatorNodeId::cluster("g1");
    let member = NavigatorNodeId::cluster_member("g1", OA_PG, "warehouse");
    let publication = NavigatorNodeId::cluster_publication("g1", OA_PG, "warehouse", "cx_pub");
    let link = NavigatorNodeId::cluster_link("g1", OA_PG, "warehouse", Some("cx_pub"), &second, "warehouse", "sub_a");

    double_click_row(&app, visual, &cluster);
    wait_until(visual, "the automatic health run", |visual| view.read_with(visual, |view, _| view.runs.contains_key("g1")));
    wait_until(visual, "the sidebar object refresh", |visual| app.read_with(visual, |this, _| this.navigator.table_item(&link).is_some()));
    assert!(!app.read_with(visual, |this, _| this.navigator.is_expanded(&member)), "the background refresh does not open the sidebar");
    let runs = engine_storage::replication::runs(&db, "g1").expect("the history reads");
    assert_eq!(runs.len(), 1, "opening schedules one check, not a duplicate: {runs:?}");
    assert_eq!(runs[0].started_by, "manual");
    assert!(runs[0].result_json.contains("cx_pub") && runs[0].result_json.contains("sub_a"), "{}", runs[0].result_json);

    // The cached projection has the accepted outgoing shape when the user opens it.
    app.update(visual, |this, _| {
        if !this.navigator.is_expanded(&cluster) {
            this.navigator.toggle_expansion(&cluster);
        }
        if !this.navigator.is_expanded(&member) {
            this.navigator.toggle_expansion(&member);
        }
        if !this.navigator.is_expanded(&publication) {
            this.navigator.toggle_expansion(&publication);
        }
    });
    settle(visual);
    let row = app.read_with(visual, |this, _| {
        this.navigator.visible_rows().into_iter().find(|row| row.id == link).expect("the outgoing link is visible")
    });
    assert_eq!(row.label, "Second fixture · sub_a");
    assert!(!row.expandable && !row.disabled);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn cluster_and_member_single_clicks_toggle_and_double_clicks_open(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("tablex-cluster-clicks-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    save_mesh(&db, "g1", "warehouse mesh", vec![warehouse_node(OA_PG)]);
    let node = auto_open_node("10.0.0.1", "5432", "111");
    set_answer(&node, checks::PUBLICATIONS_SQL, vec![row(&["cx_pub", "t", "0"])]);
    let (app, visual) = rig(cx, vec![node.clone()]);
    app.update(visual, |this, _| this.replication_groups.db = Some(db.clone()));
    app.update(visual, |this, cx| this.reload_replication_clusters(cx));
    set_connected(&app, visual, true);
    tools_mark_connected(&app, visual, OA_PG);
    settle(visual);
    let cluster = NavigatorNodeId::cluster("g1");
    let member = NavigatorNodeId::cluster_member("g1", OA_PG, "warehouse");
    let publication = NavigatorNodeId::cluster_publication("g1", OA_PG, "warehouse", "cx_pub");
    let next_publication = NavigatorNodeId::cluster_publication("g1", OA_PG, "warehouse", "cx_pub_next");
    let run_count = || engine_storage::replication::runs(&db, "g1").expect("the run history reads").len();

    click_row(&app, visual, &cluster);
    assert!(app.read_with(visual, |this, _| this.navigator.is_expanded(&cluster)));
    assert!(!app.read_with(visual, |this, _| this.workspace.tabs().iter().any(|tab| tab.kind == TabKind::ReplicationGroups)), "single-click does not open the topology tab");
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the shared health coordinator"));
    wait_until(visual, "the expansion health run", |visual| view.read_with(visual, |view, _| view.runs.contains_key("g1")));
    wait_until(visual, "the expansion pub/sub refresh", |visual| {
        app.read_with(visual, |this, _| this.navigator.table_item(&publication).is_some())
    });
    assert_eq!(run_count(), 1);

    click_row(&app, visual, &cluster);
    assert!(!app.read_with(visual, |this, _| this.navigator.is_expanded(&cluster)));
    assert_eq!(run_count(), 1, "collapsing only collapses");
    click_row(&app, visual, &cluster);
    wait_until(visual, "the second expansion health run", |_| run_count() == 2);

    set_answer(&node, checks::PUBLICATIONS_SQL, vec![row(&["cx_pub_next", "t", "0"])]);
    click_row(&app, visual, &member);
    assert!(app.read_with(visual, |this, _| this.navigator.is_expanded(&member)));
    assert!(!app.read_with(visual, |this, _| this.workspace.tabs().iter().any(|tab| tab.connection_id == OA_PG)), "single-click does not open the member connection");
    assert!(!app.read_with(visual, |this, _| this.workspace.tabs().iter().any(|tab| tab.kind == TabKind::ReplicationGroups)));
    wait_until(visual, "the member expansion health run", |_| run_count() == 3);
    wait_until(visual, "the member expansion refreshes changed pub/sub", |visual| {
        app.read_with(visual, |this, _| this.navigator.table_item(&next_publication).is_some())
    });

    click_row(&app, visual, &member);
    assert!(!app.read_with(visual, |this, _| this.navigator.is_expanded(&member)));
    assert_eq!(run_count(), 3, "collapsing a member schedules no check");

    double_click_row(&app, visual, &member);
    assert!(app.read_with(visual, |this, _| this.workspace.tabs().iter().any(|tab| tab.connection_id == OA_PG)), "member double-click opens the connection");
    wait_until(visual, "the member double-click expansion check", |_| run_count() >= 4);
    double_click_row(&app, visual, &cluster);
    assert_eq!(app.read_with(visual, |this, _| this.workspace.tabs().iter().filter(|tab| tab.kind == TabKind::ReplicationGroups).count()), 1);
    assert_eq!(view.read_with(visual, |view, _| view.selected.clone()), Some("g1".into()));
    wait_until(visual, "the topology opening check", |_| run_count() >= 5);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn discovery_binds_and_reads_only_explicit_choices_and_saves_resolved_links(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    let third_id = uuid::Uuid::new_v4();
    let second = second_id.to_string();
    let third = third_id.to_string();
    let subscription = |name: &str, port: u16| SubSnapshot {
        name: name.to_string(),
        enabled: true,
        slot_name: Some(name.to_string()),
        publications: vec!["cx_pub".to_string()],
        upstream: Some(Conninfo {
            host: Some("127.0.0.1".to_string()),
            port: Some(port),
            dbname: Some("warehouse".to_string()),
            user: Some("db_owner".to_string()),
        }),
        upstream_error: None,
    };
    // Both reports exactly match saved endpoints. Neither may be matched automatically;
    // the third candidate is Production and still stays closed.
    let seed = with_discovery(
        scripted(Vec::new()),
        NodeSnapshot {
            node: NodeId { connection_id: OA_PG.to_string(), database: "warehouse".to_string() },
            subscriptions: vec![subscription("sub_b", 5433), subscription("sub_third", 5434)],
            ..Default::default()
        },
    );
    let remote = with_discovery(
        scripted(Vec::new()),
        NodeSnapshot {
            node: NodeId { connection_id: second.clone(), database: "warehouse".to_string() },
            subscriptions: vec![subscription("sub_third_to_second", 5434)],
            senders: vec![SenderSnapshot {
                slot_name: Some("sub_b".to_string()),
                application_name: Some("sub_b".to_string()),
                client_addr: Some("127.0.0.1".to_string()),
                client_port: Some(5433),
                state: "streaming".to_string(),
            }],
            ..Default::default()
        },
    );
    let third_node = with_discovery(
        scripted(Vec::new()),
        NodeSnapshot {
            node: NodeId { connection_id: third.clone(), database: "warehouse".to_string() },
            ..Default::default()
        },
    );
    let (app, visual, opened) = rig_counted(cx, vec![seed.clone(), remote.clone(), third_node.clone()]);
    push_second(&app, visual, second_id);
    push_third(&app, visual, third_id);
    app.update(visual, |this, cx| {
        this.connection_policy.set_profile(
            &third,
            crate::settings::connection::ConnectionProfile {
                type_id: crate::settings::connection::PRODUCTION.into(),
                ..Default::default()
            },
        );
        cx.notify();
    });
    assert!(app.read_with(visual, |this, _| this.connection_needs_confirmation(&third)), "the unused candidate is really Production");
    let dir = std::env::temp_dir().join(format!("tablex-discovery-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    open_on_store(&app, visual, &db);
    set_connected(&app, visual, true);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));

    let connection = NavigatorNodeId::Connection { connection: OA_PG.into() };
    oa_menu_on(&app, visual, &connection, "connection-menu-replication");
    wait_until(visual, "the seed-only discovery read", |visual| {
        view.read_with(visual, |view, _| {
            view.live.as_ref().is_some_and(|live| live.scan.nodes[0].snapshot.is_some())
        })
    });
    assert_eq!(view.read_with(visual, |view, _| view.selected.clone()), Some(DISCOVERY_DRAFT_ID.to_owned()));
    assert_eq!(*opened.lock().unwrap(), 1, "only the selected seed session opened");
    assert_eq!(seed.lock().unwrap().discovery_requests.len(), 1);
    assert!(remote.lock().unwrap().discovery_requests.is_empty());
    assert!(third_node.lock().unwrap().discovery_requests.is_empty());
    assert!(view.read_with(visual, |view, _| {
        let live = view.live.as_ref().unwrap();
        live.scan.nodes.len() == 3
            && live.scan.links.len() == 2
            && live.scan.nodes[1..].iter().all(|node| node.binding.is_none() && node.snapshot.is_none())
            && live.scan.links.iter().all(|link| !link.resolved)
    }), "exact saved endpoints still remain grey and unbound");
    assert_eq!(view.read_with(visual, |view, _| view.diagram_counts_for_test()), Some((3, 2, 2)));
    assert!(engine_storage::replication::list(&db).unwrap().is_empty(), "discovery saves no record");
    assert!(app.read_with(visual, |this, _| {
        let members = &this.navigator.cluster(DISCOVERY_DRAFT_ID).expect("the temporary cluster").members;
        members.len() == 1 && members[0].connection_id == OA_PG
    }), "synthetic remote keys never enter the sidebar as connections");
    assert!(visual.debug_bounds("replication-discovery-read-bound").is_none());
    assert!(visual.debug_bounds("replication-discovery-confirm-0").is_none());
    assert!(visual.debug_bounds("replication-discovery-editor").is_none());
    assert!(visual.debug_bounds("replication-discovery-edit-topology").is_none());

    wait_until(visual, "the remote connection Select", |visual| {
        visual.debug_bounds("replication-remote-select-1").is_some()
    });
    let select = visual.debug_bounds("replication-remote-select-1").unwrap();
    visual.simulate_click(select.center(), Default::default());
    settle(visual);
    let second_selector: &'static str = Box::leak(format!("replication-remote-choice-{second}").into_boxed_str());
    let third_selector: &'static str = Box::leak(format!("replication-remote-choice-{third}").into_boxed_str());
    assert!(visual.debug_bounds(second_selector).is_some());
    assert!(visual.debug_bounds(third_selector).is_some());
    visual.simulate_input("Second");
    settle(visual);
    assert!(visual.debug_bounds(second_selector).is_some(), "the search keeps the matching connection");
    assert!(visual.debug_bounds(third_selector).is_none(), "the search filters the other connection");
    assert_eq!(*opened.lock().unwrap(), 1, "opening and filtering the Select performs no I/O");
    let choice = visual.debug_bounds(second_selector).unwrap();
    visual.simulate_click(choice.center(), Default::default());
    settle(visual);
    wait_until(visual, "the assigned connection read", |visual| {
        view.read_with(visual, |view, _| {
            view.live.as_ref().is_some_and(|live| live.scan.nodes[1].snapshot.is_some())
        })
    });
    assert!(view.read_with(visual, |view, _| {
        let node = &view.live.as_ref().unwrap().scan.nodes[1];
        node.binding.as_ref().is_some_and(|id| id.connection_id == second) && node.snapshot.is_some()
    }));
    assert_eq!(*opened.lock().unwrap(), 2, "assignment reads only the explicitly chosen connection");
    assert_eq!(seed.lock().unwrap().discovery_requests.len(), 1, "the seed is not rescanned");
    assert_eq!(remote.lock().unwrap().discovery_requests.len(), 1);
    assert!(third_node.lock().unwrap().discovery_requests.is_empty(), "the unbound third connection is never opened");
    assert!(view.read_with(visual, |view, _| {
        let live = view.live.as_ref().unwrap();
        live.scan.nodes.len() == 3
            && live.scan.links.len() == 3
            && live.scan.links[0].resolved
            && !live.scan.links[1].resolved
            && !live.scan.links[2].resolved
            && live.scan.links[2].subscription == "sub_third_to_second"
            && live.scan.nodes[2].binding.is_none()
            && live.scan.nodes[2].snapshot.is_none()
    }), "the assigned report completes the display and leaves the new peer grey");
    assert_eq!(view.read_with(visual, |view, _| view.diagram_counts_for_test()), Some((3, 3, 2)));
    assert!(app.read_with(visual, |this, _| {
        let members = &this.navigator.cluster(DISCOVERY_DRAFT_ID).expect("the temporary cluster").members;
        members.len() == 2
            && members.iter().any(|member| member.connection_id == OA_PG)
            && members.iter().any(|member| member.connection_id == second)
            && members.iter().all(|member| member.connection_id != third)
    }), "only the explicit seed and binding are projected");
    assert!(engine_storage::replication::list(&db).unwrap().is_empty(), "resolving a link does not save it");

    // Expand the remaining grey box through the same live discovery Select. No
    // manual editor or second overlay arc-set is involved.
    wait_until(visual, "the third connection Select", |visual| {
        visual.debug_bounds("replication-remote-select-2").is_some()
    });
    let third_select = visual.debug_bounds("replication-remote-select-2").unwrap();
    visual.simulate_click(third_select.center(), Default::default());
    settle(visual);
    visual.simulate_input("Third");
    settle(visual);
    let third_choice = visual.debug_bounds(third_selector).expect("the live Select keeps fuzzy search");
    visual.simulate_click(third_choice.center(), Default::default());
    settle(visual);
    wait_until(visual, "the third assigned connection read", |visual| {
        view.read_with(visual, |view, _| {
            view.live.as_ref().is_some_and(|live| live.scan.nodes[2].snapshot.is_some())
        })
    });
    assert_eq!(*opened.lock().unwrap(), 3, "the third assignment reads only the third connection");
    assert_eq!(seed.lock().unwrap().discovery_requests.len(), 1);
    assert_eq!(remote.lock().unwrap().discovery_requests.len(), 1);
    assert_eq!(third_node.lock().unwrap().discovery_requests.len(), 1);
    assert!(view.read_with(visual, |view, _| {
        let live = view.live.as_ref().unwrap();
        live.scan.nodes[2].binding.as_ref().is_some_and(|id| id.connection_id == third)
            && live.scan.nodes[2].snapshot.is_some()
            && live.scan.links.len() == 3
            && live.scan.links.iter().all(|link| link.resolved)
    }), "all directed reports resolve between the three explicitly read nodes");
    assert_eq!(view.read_with(visual, |view, _| view.diagram_counts_for_test()), Some((3, 3, 0)));
    assert!(visual.debug_bounds("replication-save").is_some(), "direct Save is available");
    assert!(visual.debug_bounds("replication-discovery-edit-topology").is_none());
    assert!(engine_storage::replication::list(&db).unwrap().is_empty(), "Save remains explicit");

    type_group_name(visual, "discovered mesh");
    oa_click(visual, "replication-save");
    settle(visual);
    let records = engine_storage::replication::list(&db).expect("the saved group reads");
    assert_eq!(records.len(), 1);
    let group = Group::from_record(records[0].clone()).expect("the saved body parses");
    assert_eq!(group.body.topology, Topology::Custom);
    assert_eq!(group.body.nodes.len(), 3);
    assert_eq!(group.body.pairs.len(), 3);
    let names = crate::app::replication_group::clusters::sidebar_link_names(&records[0]);
    assert_eq!(names.len(), 3);
    assert!(names.iter().any(|name| {
        name.publisher.connection_id == second
            && name.subscriber.connection_id == OA_PG
            && name.subscription == "sub_b"
    }));
    assert!(names.iter().any(|name| {
        name.publisher.connection_id == third
            && name.subscriber.connection_id == OA_PG
            && name.subscription == "sub_third"
    }));
    assert!(names.iter().any(|name| {
        name.publisher.connection_id == third
            && name.subscriber.connection_id == second
            && name.subscription == "sub_third_to_second"
    }));
    assert!(view.read_with(visual, |view, _| view.live.is_none()), "saving clears the transient discovery");
    assert_eq!(*opened.lock().unwrap(), 3, "saving the resolved Custom topology opens no health session");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn discovery_same_connection_selection_joins_grey_boxes_without_a_second_read(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    let second = second_id.to_string();
    let seed = with_discovery(
        scripted(Vec::new()),
        NodeSnapshot {
            node: NodeId { connection_id: OA_PG.to_string(), database: "warehouse".to_string() },
            subscriptions: vec![SubSnapshot {
                name: "sub_b".to_string(),
                enabled: true,
                slot_name: Some("sub_b".to_string()),
                publications: vec!["cx_pub".to_string()],
                upstream: Some(Conninfo {
                    host: Some("127.0.0.1".to_string()),
                    port: Some(5433),
                    dbname: Some("warehouse".to_string()),
                    user: Some("db_owner".to_string()),
                }),
                upstream_error: None,
            }],
            senders: vec![SenderSnapshot {
                slot_name: Some("sub_back".to_string()),
                application_name: Some("sub_back".to_string()),
                client_addr: Some("10.0.0.2".to_string()),
                client_port: Some(5433),
                state: "streaming".to_string(),
            }],
            ..Default::default()
        },
    );
    // A successful but empty read and a conflicting actual port keep the reported
    // aliases grey until the user explicitly confirms the same connection again.
    let remote = with_discovery(
        scripted(Vec::new()),
        NodeSnapshot {
            node: NodeId { connection_id: second.clone(), database: "warehouse".to_string() },
            server_addr: Some("10.0.0.2".to_string()),
            server_port: Some(6433),
            ..Default::default()
        },
    );
    let (app, visual, opened) = rig_counted(cx, vec![seed.clone(), remote.clone()]);
    push_second(&app, visual, second_id);
    let dir = std::env::temp_dir().join(format!("tablex-discovery-join-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    open_on_store(&app, visual, &db);
    set_connected(&app, visual, true);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));

    let connection = NavigatorNodeId::Connection { connection: OA_PG.into() };
    oa_menu_on(&app, visual, &connection, "connection-menu-replication");
    wait_until(visual, "the seed discovery read", |visual| {
        view.read_with(visual, |view, _| {
            view.live.as_ref().is_some_and(|live| live.scan.nodes[0].snapshot.is_some())
        })
    });
    assert_eq!(view.read_with(visual, |view, _| {
        let live = view.live.as_ref().unwrap();
        (live.scan.nodes.len(), live.scan.links.len())
    }), (3, 2));

    let second_selector: &'static str = Box::leak(format!("replication-remote-choice-{second}").into_boxed_str());
    wait_until(visual, "the first remote Select", |visual| {
        visual.debug_bounds("replication-remote-select-1").is_some()
    });
    let select = visual.debug_bounds("replication-remote-select-1").unwrap();
    visual.simulate_click(select.center(), Default::default());
    settle(visual);
    let choice = visual.debug_bounds(second_selector).expect("the first connection choice");
    visual.simulate_click(choice.center(), Default::default());
    settle(visual);
    wait_until(visual, "the first assigned read", |visual| {
        view.read_with(visual, |view, _| {
            view.live.as_ref().is_some_and(|live| {
                live.scan.nodes.iter().any(|node| {
                    node.binding.as_ref().is_some_and(|id| id.connection_id == second) && node.snapshot.is_some()
                })
            })
        })
    });
    settle(visual);
    assert_eq!(remote.lock().unwrap().discovery_requests.len(), 1);
    assert_eq!(*opened.lock().unwrap(), 2);

    let (grey_key, grey_index, snapshot_before) = view.read_with(visual, |view, _| {
        let live = view.live.as_ref().unwrap();
        let (index, node) = live.scan.nodes.iter().enumerate().find(|(_, node)| node.binding.is_none()).expect("a grey alias remains");
        let survivor = live.scan.nodes.iter().find(|node| {
            node.binding.as_ref().is_some_and(|id| id.connection_id == second)
        }).unwrap();
        (node.key.clone(), index, survivor.snapshot.clone().unwrap())
    });
    assert!(grey_index >= 2, "the grey alias has its own Select: {grey_key}");
    let grey_select: &'static str = Box::leak(format!("replication-remote-select-{grey_index}").into_boxed_str());
    wait_until(visual, "the grey alias Select", |visual| visual.debug_bounds(grey_select).is_some());
    let select = visual.debug_bounds(grey_select).unwrap();
    visual.simulate_click(select.center(), Default::default());
    settle(visual);
    let choice = visual.debug_bounds(second_selector).expect("the assigned connection remains available to join");
    visual.simulate_click(choice.center(), Default::default());
    settle(visual);

    wait_until(visual, "the explicit same-connection join", |visual| {
        view.read_with(visual, |view, _| {
            view.live.as_ref().is_some_and(|live| {
                live.scan.nodes.len() == 2
                    && live.scan.links.len() == 2
                    && live.scan.links.iter().all(|link| link.resolved)
            })
        })
    });
    assert_eq!(remote.lock().unwrap().discovery_requests.len(), 1, "joining reuses the existing snapshot");
    assert_eq!(seed.lock().unwrap().discovery_requests.len(), 1);
    assert_eq!(*opened.lock().unwrap(), 2, "joining opens no additional session");
    assert!(view.read_with(visual, |view, _| {
        let live = view.live.as_ref().unwrap();
        let survivor = live.scan.nodes.iter().find(|node| {
            node.binding.as_ref().is_some_and(|id| id.connection_id == second)
        }).unwrap();
        survivor.snapshot.as_ref() == Some(&snapshot_before)
            && live.scan.nodes.iter().all(|node| node.binding.is_some())
            && live.scan.links.iter().any(|link| {
                link.publisher == survivor.key && link.subscriber == "seed" && link.subscription == "sub_b"
            })
            && live.scan.links.iter().any(|link| {
                link.publisher == "seed" && link.subscriber == survivor.key && link.subscription == "sub_back"
            })
    }), "one node keeps both directed arcs and the original snapshot");
    assert!(engine_storage::replication::list(&db).unwrap().is_empty(), "joining writes no storage");

    // A later snapshot application rebuilds through the same production path and
    // must not recreate the explicitly joined grey aliases.
    view.update(visual, |view, _| {
        let live = view.live.as_mut().unwrap();
        let key = live.scan.nodes.iter().find(|node| {
            node.binding.as_ref().is_some_and(|id| id.connection_id == second)
        }).unwrap().key.clone();
        live.scan.apply_remote_snapshot(&key, snapshot_before, Vec::new());
    });
    settle(visual);
    assert!(view.read_with(visual, |view, _| {
        let live = view.live.as_ref().unwrap();
        live.scan.nodes.len() == 2 && live.scan.links.len() == 2 && live.scan.links.iter().all(|link| link.resolved)
    }));
    assert_eq!(remote.lock().unwrap().discovery_requests.len(), 1);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn discovery_closed_assignment_resumes_only_the_assigned_box(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    let third_id = uuid::Uuid::new_v4();
    let second = second_id.to_string();
    let third = third_id.to_string();
    let subscription = |name: &str, port: u16| SubSnapshot {
        name: name.to_string(),
        enabled: true,
        slot_name: Some(name.to_string()),
        publications: Vec::new(),
        upstream: Some(Conninfo {
            host: Some("127.0.0.1".to_string()),
            port: Some(port),
            dbname: Some("warehouse".to_string()),
            user: Some("db_owner".to_string()),
        }),
        upstream_error: None,
    };
    let seed = with_discovery(
        scripted(Vec::new()),
        NodeSnapshot {
            node: NodeId { connection_id: OA_PG.to_string(), database: "warehouse".to_string() },
            subscriptions: vec![subscription("sub_third", 5434), subscription("sub_second", 5433)],
            ..Default::default()
        },
    );
    let second_node = with_discovery(
        scripted(Vec::new()),
        NodeSnapshot {
            node: NodeId { connection_id: second.clone(), database: "warehouse".to_string() },
            ..Default::default()
        },
    );
    let third_node = with_discovery(
        scripted(Vec::new()),
        NodeSnapshot {
            node: NodeId { connection_id: third.clone(), database: "warehouse".to_string() },
            ..Default::default()
        },
    );
    // Sessions are injected in open order: the seed, then the assigned third node.
    let (app, visual, opened) = rig_counted(cx, vec![seed.clone(), third_node.clone(), second_node.clone()]);
    push_second(&app, visual, second_id);
    push_third(&app, visual, third_id);
    let dir = std::env::temp_dir().join(format!("tablex-discovery-closed-assignment-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    open_on_store(&app, visual, &db);
    set_connected(&app, visual, true);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    let connection = NavigatorNodeId::Connection { connection: OA_PG.into() };
    oa_menu_on(&app, visual, &connection, "connection-menu-replication");
    wait_until(visual, "the seed read", |visual| {
        view.read_with(visual, |view, _| {
            view.live.as_ref().is_some_and(|live| live.scan.nodes[0].snapshot.is_some())
        })
    });

    // Arrange the other bound box directly; it must not be read by the third node's resume.
    view.update(visual, |view, _| {
        let live = view.live.as_mut().unwrap();
        assert!(live.scan.bind(
            "remote-1",
            NodeId { connection_id: second.clone(), database: "warehouse".to_string() },
            "Second fixture".to_string(),
        ));
    });
    assert_eq!(*opened.lock().unwrap(), 1);
    assert!(second_node.lock().unwrap().discovery_requests.is_empty());

    let closed_third = third.clone();
    app.update(visual, |this, _| {
        this.connected_override = Some(std::sync::Arc::new(move |connection: &str| connection != closed_third));
    });
    view.update(visual, |view, cx| view.bind_remote_for_test("remote-0", &third, cx));
    settle(visual);
    assert!(view.read_with(visual, |view, _| {
        let live = view.live.as_ref().unwrap();
        live.scan.nodes[1].binding.as_ref().is_some_and(|id| id.connection_id == third)
            && live.scan.nodes[1].snapshot.is_none()
            && live.scan.nodes[2].binding.as_ref().is_some_and(|id| id.connection_id == second)
            && live.scan.nodes[2].snapshot.is_none()
    }));
    assert_eq!(*opened.lock().unwrap(), 1, "a closed assignment waits before reading");
    assert!(visual.debug_bounds("replication-discovery-pending").is_none(), "the reading status row is removed");
    assert!(visual.debug_bounds("replication-groups-notice").is_none(), "the duplicate opening notice is removed");
    assert!(third_node.lock().unwrap().discovery_requests.is_empty());
    assert!(second_node.lock().unwrap().discovery_requests.is_empty());

    set_connected(&app, visual, true);
    app.update(visual, |this, cx| this.replication_connection_came_up(&third, cx));
    wait_until(visual, "only the closed assignment resumes", |visual| {
        view.read_with(visual, |view, _| {
            view.live.as_ref().is_some_and(|live| live.scan.nodes[1].snapshot.is_some())
        })
    });
    assert_eq!(*opened.lock().unwrap(), 2, "only the assigned third session opens");
    assert_eq!(seed.lock().unwrap().discovery_requests.len(), 1);
    assert!(second_node.lock().unwrap().discovery_requests.is_empty(), "the other bound box is not read");
    assert_eq!(third_node.lock().unwrap().discovery_requests.len(), 1);
    assert!(view.read_with(visual, |view, _| view.live.as_ref().unwrap().scan.nodes[2].snapshot.is_none()));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn discovery_assigned_read_failure_is_visible_and_opens_no_other_node(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    let third_id = uuid::Uuid::new_v4();
    let second = second_id.to_string();
    let third = third_id.to_string();
    let subscription = |name: &str, port: u16| SubSnapshot {
        name: name.to_string(),
        enabled: true,
        slot_name: Some(name.to_string()),
        publications: Vec::new(),
        upstream: Some(Conninfo {
            host: Some("127.0.0.1".to_string()),
            port: Some(port),
            dbname: Some("warehouse".to_string()),
            user: Some("db_owner".to_string()),
        }),
        upstream_error: None,
    };
    let seed = with_discovery(
        scripted(Vec::new()),
        NodeSnapshot {
            node: NodeId { connection_id: OA_PG.to_string(), database: "warehouse".to_string() },
            subscriptions: vec![subscription("sub_second", 5433), subscription("sub_third", 5434)],
            ..Default::default()
        },
    );
    let failing = scripted(Vec::new());
    failing.lock().unwrap().discovery = Some(Err(ReadError::Failed("the bound server is down".to_string())));
    let healthy = with_discovery(
        scripted(Vec::new()),
        NodeSnapshot {
            node: NodeId { connection_id: third.clone(), database: "warehouse".to_string() },
            ..Default::default()
        },
    );
    let (app, visual, opened) = rig_counted(cx, vec![seed, failing.clone(), healthy.clone()]);
    push_second(&app, visual, second_id);
    push_third(&app, visual, third_id);
    let dir = std::env::temp_dir().join(format!("tablex-discovery-failure-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    open_on_store(&app, visual, &db);
    set_connected(&app, visual, true);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    let connection = NavigatorNodeId::Connection { connection: OA_PG.into() };
    oa_menu_on(&app, visual, &connection, "connection-menu-replication");
    wait_until(visual, "the seed read", |visual| {
        view.read_with(visual, |view, _| {
            view.live.as_ref().is_some_and(|live| live.scan.nodes[0].snapshot.is_some())
        })
    });

    // The real Select path is covered by the preceding interaction test; this wrapper
    // drives the same assigned-read path without depending on dropdown hit-testing.
    view.update(visual, |view, cx| view.bind_remote_for_test("remote-0", &second, cx));
    wait_until(visual, "the assigned read failure", |visual| {
        view.read_with(visual, |view, _| {
            view.live.as_ref().is_some_and(|live| live.scan.nodes[1].read_failed)
        })
    });
    assert_eq!(*opened.lock().unwrap(), 2, "only the seed and failing assigned node open");
    assert_eq!(failing.lock().unwrap().discovery_requests.len(), 1);
    assert!(healthy.lock().unwrap().discovery_requests.is_empty(), "no other saved connection opens");
    assert!(view.read_with(visual, |view, _| {
        let live = view.live.as_ref().unwrap();
        live.scan.nodes[1].error.as_deref() == Some("the bound server is down")
            && live.scan.nodes[2].binding.is_none()
            && live.scan.nodes[2].snapshot.is_none()
            && live.scan.links.iter().all(|link| !link.resolved)
            && view.notice.as_deref() == Some("the bound server is down")
    }), "the assigned failure remains visible without the removed review rows");
    assert!(engine_storage::replication::list(&db).unwrap().is_empty());
    std::fs::remove_dir_all(&dir).unwrap();
}
