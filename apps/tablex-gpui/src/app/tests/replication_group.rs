// The central Replication groups page: the real tab opened against a scripted
// PostgreSQL (a fake session that answers each constant read), the detection seeded
// from a connection's menu, the status map and its health runs, and the save of a
// detected group into a temp store. Read-only: no test writes to a server.

use crate::app::dashboard::{DashSession, Injected};
use crate::app::replication_group::checks;
use crate::app::replication_group::model::{body_json, ConflictPolicy, Group, GroupBody, NodeRef, Topology};
use crate::sql_account::catalog::{ReadError, TextRows};

/// One scripted node: what each constant read answers, by a needle of the statement.
#[derive(Default)]
struct ScriptedNode {
    answers: Vec<(&'static str, Result<TextRows, ReadError>)>,
    statements: Vec<String>,
}

type NodeState = std::sync::Arc<std::sync::Mutex<ScriptedNode>>;

struct FakeSession(NodeState);

impl DashSession for FakeSession {
    fn rows(&mut self, sql: &str) -> Result<TextRows, ReadError> {
        let mut state = self.0.lock().unwrap();
        state.statements.push(sql.to_owned());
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
    fn driver_replication_health(&mut self) -> Option<Result<serde_json::Value, ReadError>> {
        let rows = checks::CheckRows {
            identity: self.rows(checks::IDENTITY_SQL),
            cluster: self.rows(checks::CLUSTER_SQL),
            subscriptions: self.rows(checks::SUBSCRIPTIONS_SQL),
            workers: self.rows(checks::WORKERS_SQL),
            errors: self.rows(checks::ERRORS_SQL),
            slots: self.rows(checks::SLOTS_SQL),
            origins: self.rows(checks::ORIGINS_SQL),
            sequences: self.rows(checks::SEQUENCES_SQL),
            publications: self.rows(checks::PUBLICATIONS_SQL),
            tables: self.rows(checks::TABLES_SQL),
        };
        let health = checks::node_health(&rows);
        Some(Ok(serde_json::to_value(health).expect("the health serializes")))
    }

    /// The scripted discovery reply, same idea: the constant reads through the
    /// engine's snapshot parser, serialized as the driver's reply.
    fn driver_replication_discover(&mut self, request: &serde_json::Value) -> Option<Result<serde_json::Value, ReadError>> {
        use dbengine_postgres::replication::discover;
        let request: discover::DiscoverRequest = match serde_json::from_value(request.clone()) {
            Ok(request) => request,
            Err(error) => return Some(Err(ReadError::Malformed(format!("the discovery request did not parse: {error}")))),
        };
        let mut notes = Vec::new();
        let rows = discover::DiscoverRows {
            identity: self.rows(checks::IDENTITY_SQL),
            cluster: self.rows(checks::CLUSTER_SQL),
            subscriptions: self.rows(discover::SUBSCRIPTIONS_SQL),
            subscription_conninfo: self.rows(discover::SUBSCRIPTION_CONNINFO_SQL),
            senders: self.rows(discover::SENDERS_SQL),
            publications: self.rows(checks::PUBLICATIONS_SQL),
        };
        let snapshot = discover::snapshot(request.node, request.configured_host, request.configured_port, &rows, &mut notes);
        let reply = discover::DiscoverReply { snapshot, notes };
        Some(Ok(serde_json::to_value(reply).expect("the reply serializes")))
    }
}

fn row(cells: &[&str]) -> Vec<Option<String>> {
    cells.iter().map(|cell| Some((*cell).to_owned())).collect()
}

fn scripted(answers: Vec<(&'static str, TextRows)>) -> NodeState {
    std::sync::Arc::new(std::sync::Mutex::new(ScriptedNode {
        answers: answers.into_iter().map(|(needle, rows)| (needle, Ok(rows))).collect(),
        statements: Vec::new(),
    }))
}

/// The fixture app whose injected sessions script `nodes` in the order they open: one
/// per scanned connection, in target order.
fn rig(cx: &mut TestAppContext, nodes: Vec<NodeState>) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext) {
    let (app, visual, _, _) = oa_pg(cx);
    // The page stacks its list, detection card and map past 900px: a user scrolls, but
    // these tests click by coordinate, so give them a window that fits the content —
    // the same idiom oa_pg uses for the navigator.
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


#[gpui::test]
fn the_menu_opens_the_central_page_with_the_detection_seeded(cx: &mut TestAppContext) {
    // One spare node keeps the rig's session factory total if anything ever asks:
    // opening the page reads only the store, and one checked target does not scan.
    let (app, visual) = rig(cx, vec![mesh_node()]);
    let connection = NavigatorNodeId::Connection { connection: OA_PG.into() };
    assert!(menu_has(&app, visual, &connection, "connection-menu-replication"));
    oa_menu_on(&app, visual, &connection, "connection-menu-replication");
    settle(visual);
    // The central page opens, one singleton tab, its detection card seeded from the
    // connection: the target pre-ticked, no scan while it is the only one.
    assert_eq!(app.read_with(visual, |this, _| this.workspace.tabs().iter().filter(|tab| tab.kind == TabKind::ReplicationGroups).count()), 1);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    assert!(
        view.read_with(visual, |view, _| view.targets.iter().find(|target| target.connection_id == OA_PG).is_some_and(|target| target.checked)),
        "the seeded connection is pre-ticked"
    );
    assert!(view.read_with(visual, |view, _| view.detection.is_none()), "one checked target does not scan");
    for selector in ["replication-run-detect", "replication-target-0", "replication-group-name", "replication-save"] {
        assert!(visual.debug_bounds(selector).is_some(), "{selector}");
    }
    // Asking again shows the same page, never a second tab.
    oa_menu_on(&app, visual, &connection, "connection-menu-replication");
    settle(visual);
    assert_eq!(app.read_with(visual, |this, _| this.workspace.tabs().iter().filter(|tab| tab.kind == TabKind::ReplicationGroups).count()), 1);
    // A server without PostgreSQL is refused, and the way in says why.
    let sqlite = crate::ui_fixture::SQLITE_ID;
    assert!(!app.read_with(visual, |this, _| this.replication_supported(sqlite)), "{sqlite}");
    visual.update(|window, cx| app.update(cx, |this, cx| this.open_replication(sqlite, window, cx)));
    settle(visual);
    let notice = app.read_with(visual, |this, _| this.sidebar.notice.clone());
    assert!(notice.as_deref().is_some_and(|text| text.contains("PostgreSQL")), "{notice:?}");
    assert_eq!(app.read_with(visual, |this, _| this.workspace.tabs().iter().filter(|tab| tab.kind == TabKind::ReplicationGroups).count()), 1);
}

#[gpui::test]
fn the_detection_finds_the_mesh_between_two_connections_and_saves_the_group(cx: &mut TestAppContext) {
    // The seeded connection (the Postgres fixture, database `warehouse`) and a second
    // fixture connection, each subscribing to the other with the other's conninfo.
    let second_id = uuid::Uuid::new_v4();
    let a = scripted(vec![
        ("pg_publication", vec![]),
        ("subname FROM pg_subscription", vec![]),
        ("current_database()", vec![row(&["warehouse", "db_owner", "PostgreSQL 16.4", "10.0.0.1", "5432"])]),
        ("pg_control_system()", vec![row(&["111"])]),
        ("subslotname FROM", vec![row(&["a_from_b", "t", "none", "a_slot"])]),
        ("subconninfo", vec![row(&["a_from_b", "host=127.0.0.1 port=5433 dbname=warehouse user=db_owner"])]),
        ("pg_stat_replication", vec![]),
    ]);
    let b = scripted(vec![
        ("pg_publication", vec![]),
        ("subname FROM pg_subscription", vec![]),
        ("current_database()", vec![row(&["warehouse", "db_owner", "PostgreSQL 16.4", "10.0.0.2", "5433"])]),
        ("pg_control_system()", vec![row(&["222"])]),
        ("subslotname FROM", vec![row(&["b_from_a", "t", "none", "b_slot"])]),
        ("subconninfo", vec![row(&["b_from_a", "host=fixture.invalid port=5432 dbname=warehouse user=db_owner"])]),
        ("pg_stat_replication", vec![]),
    ]);
    // The scan opens one session per checked connection, in target order.
    let (app, visual) = rig(cx, vec![a.clone(), b.clone()]);
    push_second(&app, visual, second_id);
    // The page opens on a temp store (never the user's database): the seeding reads it
    // for the group peers, and the save writes it.
    let dir = std::env::temp_dir().join(format!("tablex-replication-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    visual.update(|window, cx| app.update(cx, |this, cx| this.open_replication_groups(window, cx)));
    settle(visual);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    view.update(visual, |view, cx| {
        view.db = db.clone();
        view.reload(cx);
    });
    settle(visual);
    // The menu seeds the detection from the fixture connection: pre-ticked, no peers in
    // the empty store, so no scan yet.
    let connection = NavigatorNodeId::Connection { connection: OA_PG.into() };
    oa_menu_on(&app, visual, &connection, "connection-menu-replication");
    settle(visual);
    assert!(view.read_with(visual, |view, _| view.detection.is_none()), "one checked target does not scan");
    // Check the second connection, then detect.
    let index = view.read_with(visual, |view, _| {
        view.targets.iter().position(|target| target.connection_id == second_id.to_string()).expect("the second connection is a target")
    });
    view.update(visual, |view, cx| view.toggle_target(index, true, cx));
    oa_click(visual, "replication-run-detect");
    wait_until(visual, "the detection to finish", |visual| view.read_with(visual, |view, _| view.detection.is_some()));
    settle(visual);
    let detection = view.read_with(visual, |view, _| view.detection.clone().expect("a run").expect("the reads answered"));
    assert_eq!(detection.edges.len(), 2, "{detection:?}");
    assert_eq!(detection.topology, Some(Topology::FullMesh));
    assert!(detection.unmatched.is_empty(), "{:?}", detection.unmatched);
    for selector in ["replication-edge", "replication-topology"] {
        assert!(visual.debug_bounds(selector).is_some(), "{selector}");
    }
    // Name the group and save it: the page reloads around it.
    visual.update(|window, cx| {
        view.update(cx, |view, cx| view.group_name.update(cx, |state, cx| state.set_value("warehouse mesh", window, cx)));
    });
    oa_click(visual, "replication-save");
    settle(visual);
    let groups = engine_storage::replication::list(&db).expect("the temp store reads");
    assert_eq!(groups.len(), 1);
    let group = Group::from_record(groups[0].clone()).expect("a known family");
    assert_eq!(group.record.name, "warehouse mesh");
    assert_eq!(group.body.nodes.len(), 2);
    assert_eq!(group.body.topology, Topology::FullMesh);
    assert_eq!(group.body.pairs().len(), 2);
    assert_eq!(view.read_with(visual, |view, _| view.rows.len()), 1, "the saved group lists");
    let notice = view.read_with(visual, |view, _| view.notice.clone());
    assert!(notice.as_deref().is_some_and(|text| text.contains("saved")), "{notice:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn the_monitor_button_saves_a_health_task_for_the_saved_group(cx: &mut TestAppContext) {
    // A page with a detected mesh, built as the detection test builds it: the Postgres
    // fixture and a second fixture connection, each subscribing to the other.
    let second_id = uuid::Uuid::new_v4();
    let a = scripted(vec![
        ("pg_publication", vec![]),
        ("subname FROM pg_subscription", vec![]),
        ("current_database()", vec![row(&["warehouse", "db_owner", "PostgreSQL 16.4", "10.0.0.1", "5432"])]),
        ("pg_control_system()", vec![row(&["111"])]),
        ("subslotname FROM", vec![row(&["a_from_b", "t", "none", "a_slot"])]),
        ("subconninfo", vec![row(&["a_from_b", "host=127.0.0.1 port=5433 dbname=warehouse user=db_owner"])]),
        ("pg_stat_replication", vec![]),
    ]);
    let b = scripted(vec![
        ("pg_publication", vec![]),
        ("subname FROM pg_subscription", vec![]),
        ("current_database()", vec![row(&["warehouse", "db_owner", "PostgreSQL 16.4", "10.0.0.2", "5433"])]),
        ("pg_control_system()", vec![row(&["222"])]),
        ("subslotname FROM", vec![row(&["b_from_a", "t", "none", "b_slot"])]),
        ("subconninfo", vec![row(&["b_from_a", "host=fixture.invalid port=5432 dbname=warehouse user=db_owner"])]),
        ("pg_stat_replication", vec![]),
    ]);
    let (app, visual) = rig(cx, vec![a.clone(), b.clone()]);
    push_second(&app, visual, second_id);
    // Both stores are temp files: the group store and the tasks store.
    let dir = std::env::temp_dir().join(format!("tablex-monitor-ui-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let group_db = dir.join("groups.db");
    let tasks_db = dir.join("tasks.db");
    visual.update(|window, cx| app.update(cx, |this, cx| this.open_replication_groups(window, cx)));
    settle(visual);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    view.update(visual, |view, cx| {
        view.db = group_db.clone();
        view.reload(cx);
    });
    app.update(visual, |this, _| this.tasks.db = Some(tasks_db.clone()));
    settle(visual);
    // The menu seeds the detection; check the second connection, then detect.
    let connection = NavigatorNodeId::Connection { connection: OA_PG.into() };
    oa_menu_on(&app, visual, &connection, "connection-menu-replication");
    settle(visual);
    let index = view.read_with(visual, |view, _| {
        view.targets.iter().position(|target| target.connection_id == second_id.to_string()).expect("the second connection is a target")
    });
    view.update(visual, |view, cx| view.toggle_target(index, true, cx));
    oa_click(visual, "replication-run-detect");
    wait_until(visual, "the detection to finish", |visual| view.read_with(visual, |view, _| view.detection.is_some()));
    settle(visual);
    // Name the group, save it, then monitor it.
    visual.update(|window, cx| {
        view.update(cx, |view, cx| view.group_name.update(cx, |state, cx| state.set_value("warehouse mesh", window, cx)));
    });
    oa_click(visual, "replication-save");
    settle(visual);
    assert!(view.read_with(visual, |view, _| view.saved_group_id.is_some()), "the group saved");
    oa_click(visual, "replication-monitor");
    settle(visual);
    let tasks = engine_storage::tasks::list(&tasks_db).expect("the tasks store reads");
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    assert_eq!(tasks[0].kind, "replication_health");
    assert!(!tasks[0].connection_id.is_empty(), "the task names a connection");
    assert!(tasks[0].settings_json.contains("group_id"), "{}", tasks[0].settings_json);
    assert!(tasks[0].schedule_json.contains("every"), "{}", tasks[0].schedule_json);
    assert!(tasks[0].enabled);
    let notice = view.read_with(visual, |view, _| view.notice.clone());
    assert!(notice.as_deref().is_some_and(|text| text.contains("Monitoring") || text.contains("monitor")), "{notice:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

// ---- The central Replication groups page ---------------------------------------------------

/// A healthy mesh node for the central page: every privilege read answers, no gaps.
fn mesh_node() -> NodeState {
    scripted(vec![
        ("server_version_num", vec![row(&["160004"])]),
        ("pg_roles", vec![row(&["db_owner", "t", "f", "f", "f", "t", "t", "f", "-1", "infinity"])]),
        ("pg_has_role", vec![row(&["t"])]),
        ("has_database_privilege", vec![row(&["warehouse", "t"])]),
        ("SHOW wal_level", vec![row(&["logical"])]),
        ("has_table_privilege", vec![]),
        ("pg_get_userbyid", vec![]),
        ("pg_publication", vec![]),
        ("subname FROM pg_subscription", vec![]),
    ])
}
/// A healthy node for the map's Check now: the eight constant health reads answer.
fn health_node() -> NodeState {
    scripted(vec![
        (checks::IDENTITY_SQL, vec![row(&["warehouse", "db_owner", "PostgreSQL 16.4", "10.0.0.1", "5432"])]),
        (checks::CLUSTER_SQL, vec![row(&["111"])]),
        (checks::SUBSCRIPTIONS_SQL, vec![]),
        (checks::WORKERS_SQL, vec![]),
        (checks::ERRORS_SQL, vec![]),
        (checks::SLOTS_SQL, vec![]),
        (checks::ORIGINS_SQL, vec![]),
        (checks::SEQUENCES_SQL, vec![]),
        (checks::TABLES_SQL, vec![]),
    ])
}

/// A health node whose ten reads all answer cleanly: no notes, no warnings.
fn clean_health_node() -> NodeState {
    scripted(vec![
        (checks::IDENTITY_SQL, vec![row(&["warehouse", "db_owner", "PostgreSQL 16.4", "10.0.0.1", "5432"])]),
        (checks::CLUSTER_SQL, vec![row(&["111"])]),
        (checks::SUBSCRIPTIONS_SQL, vec![]),
        (checks::WORKERS_SQL, vec![]),
        (checks::ERRORS_SQL, vec![]),
        (checks::SLOTS_SQL, vec![]),
        (checks::ORIGINS_SQL, vec![]),
        (checks::SEQUENCES_SQL, vec![]),
        ("puballtables", vec![]),
        (checks::TABLES_SQL, vec![]),
    ])
}

#[gpui::test]
fn the_central_page_maps_the_selected_group_and_checks_it_now(cx: &mut TestAppContext) {
    // A temp store with a saved two-node group and one recorded run that colors the
    // fixture node Warn and the second Normal.
    let dir = std::env::temp_dir().join(format!("tablex-map-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    let second_id = uuid::Uuid::new_v4();
    let body = GroupBody {
        nodes: vec![
            NodeRef { connection_id: OA_PG.to_string(), database: "warehouse".into(), admin_connection_id: None, advertised: None, initialize: false },
            NodeRef { connection_id: second_id.to_string(), database: "warehouse".into(), admin_connection_id: None, advertised: None, initialize: false },
        ],
        topology: Topology::FullMesh,
        pairs: Vec::new(),
        conflict_policy: ConflictPolicy::DisjointOwnership,
    };
    engine_storage::replication::save(
        &db,
        &engine_storage::replication::GroupRecord {
            id: "g1".into(),
            name: "warehouse mesh".into(),
            family: ConnectionKind::Postgres.driver_id().to_owned(),
            body_json: body_json(None, &body),
            created_at: 1.0,
            updated_at: 1.0,
        },
    )
    .expect("the group saves");
    let result_json = serde_json::json!([
        {"connection_id": OA_PG, "database": "warehouse", "level": "Warn", "subscriptions": 1, "notes": []},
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
    // The app: the second connection saved, the central page open on the temp store.
    // Check now opens one session per node, in group order.
    let (app, visual) = rig(cx, vec![health_node(), health_node()]);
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
    visual.update(|window, cx| app.update(cx, |this, cx| this.open_replication_groups(window, cx)));
    settle(visual);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    view.update(visual, |view, cx| {
        view.db = db.clone();
        view.reload(cx);
    });
    settle(visual);
    // The selected group's map: a box per node, the footer reading the recorded run.
    wait_until(visual, "the map boxes to render", |visual| visual.debug_bounds("replication-map-node-0").is_some());
    assert!(visual.debug_bounds("replication-map-node-1").is_some(), "the second node's box");
    assert!(visual.debug_bounds("replication-map-status").is_some(), "the footer reads the last run");
    assert!(visual.debug_bounds("replication-map-check").is_some(), "the Check now button");
    // Check now runs the health reads on both nodes and records the run.
    oa_click(visual, "replication-map-check");
    wait_until(visual, "the check to finish", |visual| view.read_with(visual, |view, _| view.busy.is_none()));
    settle(visual);
    let runs = engine_storage::replication::runs(&db, "g1").expect("the history reads");
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert_eq!(runs[0].outcome, "ok", "the newest run first: {runs:?}");
    assert_eq!(runs[0].started_by, "manual");
    assert!(runs[0].result_json.contains(OA_PG), "{}", runs[0].result_json);
    // The map reloaded around the fresh run.
    assert!(visual.debug_bounds("replication-map-status").is_some());
    assert!(visual.debug_bounds("replication-map-node-0").is_some());
    // Clicking a box opens its connection (last: it switches the visible tab).
    oa_click(visual, "replication-map-node-0");
    settle(visual);
    assert!(
        app.read_with(visual, |this, _| this.workspace.tabs().iter().any(|tab| tab.kind == TabKind::Dashboard && tab.connection_id == OA_PG)),
        "the node's connection opened"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn the_map_lists_the_last_runs_problems_under_the_diagram(cx: &mut TestAppContext) {
    // A temp store with a saved two-node group and a recorded run whose first node has
    // a note: the problems list under the diagram explains the orange box.
    let dir = std::env::temp_dir().join(format!("tablex-problems-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    let second_id = uuid::Uuid::new_v4();
    let body = GroupBody {
        nodes: vec![
            NodeRef { connection_id: OA_PG.to_string(), database: "warehouse".into(), admin_connection_id: None, advertised: None, initialize: false },
            NodeRef { connection_id: second_id.to_string(), database: "warehouse".into(), admin_connection_id: None, advertised: None, initialize: false },
        ],
        topology: Topology::FullMesh,
        pairs: Vec::new(),
        conflict_policy: ConflictPolicy::DisjointOwnership,
    };
    engine_storage::replication::save(
        &db,
        &engine_storage::replication::GroupRecord {
            id: "g1".into(),
            name: "warehouse mesh".into(),
            family: ConnectionKind::Postgres.driver_id().to_owned(),
            body_json: body_json(None, &body),
            created_at: 1.0,
            updated_at: 1.0,
        },
    )
    .expect("the group saves");
    let result_json = serde_json::json!([
        {"connection_id": OA_PG, "database": "warehouse", "level": "Warn", "subscriptions": 1, "notes": ["subscription sub_a: the subscription is disabled"]},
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
    let (app, visual) = rig(cx, vec![clean_health_node(), clean_health_node()]);
    push_second(&app, visual, second_id);
    visual.update(|window, cx| app.update(cx, |this, cx| this.open_replication_groups(window, cx)));
    settle(visual);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    view.update(visual, |view, cx| {
        view.db = db.clone();
        view.reload(cx);
    });
    settle(visual);
    // The problems list explains the orange box; the clean node gets no entry.
    wait_until(visual, "the map boxes to render", |visual| visual.debug_bounds("replication-map-node-0").is_some());
    assert!(visual.debug_bounds("replication-map-problems").is_some(), "the problems list shows");
    assert!(visual.debug_bounds("replication-map-problem-0").is_some(), "the noted node is listed");
    assert!(visual.debug_bounds("replication-map-problem-1").is_none(), "the clean node is not listed");
    // A fresh check with nothing to warn about clears the list.
    oa_click(visual, "replication-map-check");
    wait_until(visual, "the check to finish", |visual| view.read_with(visual, |view, _| view.busy.is_none()));
    settle(visual);
    assert!(visual.debug_bounds("replication-map-problems").is_none(), "a clean run leaves no problems list");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn the_box_lists_the_last_runs_objects_under_the_diagram(cx: &mut TestAppContext) {
    // A temp store with a saved two-node group: the box keeps the diagram and lists the
    // objects the last run recorded under it, as tables.
    let dir = std::env::temp_dir().join(format!("tablex-objects-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    let second_id = uuid::Uuid::new_v4();
    let body = GroupBody {
        nodes: vec![
            NodeRef { connection_id: OA_PG.to_string(), database: "warehouse".into(), admin_connection_id: None, advertised: None, initialize: false },
            NodeRef { connection_id: second_id.to_string(), database: "warehouse".into(), admin_connection_id: None, advertised: None, initialize: false },
        ],
        topology: Topology::FullMesh,
        pairs: Vec::new(),
        conflict_policy: ConflictPolicy::DisjointOwnership,
    };
    engine_storage::replication::save(
        &db,
        &engine_storage::replication::GroupRecord {
            id: "g1".into(),
            name: "warehouse mesh".into(),
            family: ConnectionKind::Postgres.driver_id().to_owned(),
            body_json: body_json(None, &body),
            created_at: 1.0,
            updated_at: 1.0,
        },
    )
    .expect("the group saves");
    let (app, visual) = rig(cx, vec![clean_health_node(), clean_health_node()]);
    push_second(&app, visual, second_id);
    visual.update(|window, cx| app.update(cx, |this, cx| this.open_replication_groups(window, cx)));
    settle(visual);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    view.update(visual, |view, cx| {
        view.db = db.clone();
        view.reload(cx);
    });
    settle(visual);
    wait_until(visual, "the map boxes to render", |visual| visual.debug_bounds("replication-map-node-0").is_some());
    // No run yet: the Log tab is active and the Listing tab has not been opened.
    assert!(visual.debug_bounds("replication-objects").is_none(), "no run: no objects section");
    // The Listing tab shows its empty message until a run records objects.
    oa_click(visual, "replication-box-tab-listing");
    settle(visual);
    assert!(visual.debug_bounds("replication-objects-empty").is_some(), "no run: the listing empty message");
    assert!(visual.debug_bounds("replication-map-node-0").is_some(), "the diagram stays above the tabs");
    // A run recorded with its objects: the section appears under the diagram.
    let result_json = serde_json::json!([
        {"connection_id": OA_PG, "database": "warehouse", "level": "Normal", "subscriptions": 1, "notes": [],
         "publications": [{"name": "shop_pub", "all_tables": true, "tables": null}],
         "subscription_list": [{"name": "sub_a", "enabled": true, "ongoing": true}],
         "senders": 1},
        {"connection_id": second_id.to_string(), "database": "warehouse", "level": "Normal", "subscriptions": 0, "notes": [],
         "publications": [{"name": "analytics_pub", "all_tables": false, "tables": 2}],
         "subscription_list": [], "senders": 0},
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
            message: "2 nodes checked, worst: ok".into(),
        },
    )
    .expect("the run records");
    view.update(visual, |view, cx| view.reload(cx));
    settle(visual);
    assert!(visual.debug_bounds("replication-map-node-0").is_some(), "the diagram stays");
    assert!(visual.debug_bounds("replication-objects").is_some(), "the objects section shows");
    assert!(visual.debug_bounds("replication-objects-node-0").is_some(), "the first node's block");
    assert!(visual.debug_bounds("replication-objects-node-1").is_some(), "the second node's block");
    assert!(visual.debug_bounds("replication-objects-publication").is_some(), "the publication rows");
    assert!(visual.debug_bounds("replication-objects-subscription").is_some(), "the subscription row");
    assert!(visual.debug_bounds("replication-objects-badge").is_some(), "the status badges");
}

#[gpui::test]
fn the_log_flags_sequence_increment_drift_and_the_listing_shows_mutation_state(cx: &mut TestAppContext) {
    // A temp store with a saved two-node group and a recorded run whose sequences
    // disagree on their increment: read-only drift visibility, no writes anywhere.
    let dir = std::env::temp_dir().join(format!("tablex-drift-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    let second_id = uuid::Uuid::new_v4();
    let body = GroupBody {
        nodes: vec![
            NodeRef { connection_id: OA_PG.to_string(), database: "warehouse".into(), admin_connection_id: None, advertised: None, initialize: false },
            NodeRef { connection_id: second_id.to_string(), database: "warehouse".into(), admin_connection_id: None, advertised: None, initialize: false },
        ],
        topology: Topology::FullMesh,
        pairs: Vec::new(),
        conflict_policy: ConflictPolicy::DisjointOwnership,
    };
    engine_storage::replication::save(
        &db,
        &engine_storage::replication::GroupRecord {
            id: "g1".into(),
            name: "warehouse mesh".into(),
            family: ConnectionKind::Postgres.driver_id().to_owned(),
            body_json: body_json(None, &body),
            created_at: 1.0,
            updated_at: 1.0,
        },
    )
    .expect("the group saves");
    let run = |first_increment: i64, second_increment: i64, first_rows: i64, second_rows: i64| {
        serde_json::json!([
            {"connection_id": OA_PG, "database": "warehouse", "level": "Normal", "subscriptions": 0, "notes": [],
             "publications": [], "subscription_list": [], "senders": 0,
             "sequences": [{"schema": "public", "name": "my_seq", "last_value": 10, "increment_by": first_increment}],
             "origins": [{"external_id": "origin_1", "remote_lsn": "0/1000", "local_lsn": "0/2000"}],
             "tables": [{"schema": "public", "name": "orders", "rows": first_rows}]},
            {"connection_id": second_id.to_string(), "database": "warehouse", "level": "Normal", "subscriptions": 0, "notes": [],
             "publications": [], "subscription_list": [], "senders": 0,
             "sequences": [{"schema": "public", "name": "my_seq", "last_value": 20, "increment_by": second_increment}],
             "origins": [],
             "tables": [{"schema": "public", "name": "orders", "rows": second_rows}]},
        ])
        .to_string()
    };
    let record = |started_at: f64, result_json: String| engine_storage::replication::GroupRun {
        id: 0,
        group_id: "g1".into(),
        kind: "health".into(),
        started_at,
        duration_ms: 5,
        outcome: "ok".into(),
        started_by: "manual".into(),
        result_json,
        message: "2 nodes checked, worst: ok".into(),
    };
    engine_storage::replication::add_run(&db, &record(1000.0, run(1, 3, 5000, 4000))).expect("the run records");
    let (app, visual) = rig(cx, vec![clean_health_node(), clean_health_node()]);
    push_second(&app, visual, second_id);
    visual.update(|window, cx| app.update(cx, |this, cx| this.open_replication_groups(window, cx)));
    settle(visual);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    view.update(visual, |view, cx| {
        view.db = db.clone();
        view.reload(cx);
    });
    settle(visual);
    wait_until(visual, "the map boxes to render", |visual| visual.debug_bounds("replication-map-node-0").is_some());
    // The Log tab flags the drift: the sequence increment and the table row counts.
    assert!(visual.debug_bounds("replication-map-problems").is_some(), "the drift flags show");
    assert!(visual.debug_bounds("replication-map-problem-0").is_some(), "the sequence drift row is listed");
    assert!(visual.debug_bounds("replication-map-problem-1").is_some(), "the table count drift row is listed");
    // The Listing tab shows the mutation state per node, read-only.
    oa_click(visual, "replication-box-tab-listing");
    settle(visual);
    assert!(visual.debug_bounds("replication-objects-sequence").is_some(), "the sequences are listed");
    assert!(visual.debug_bounds("replication-objects-origin").is_some(), "the origins are listed");
    assert!(visual.debug_bounds("replication-objects-table").is_some(), "the tables are listed");
    // Matching increments raise no flag.
    oa_click(visual, "replication-box-tab-log");
    settle(visual);
    engine_storage::replication::add_run(&db, &record(2000.0, run(3, 3, 4000, 4000))).expect("the second run records");
    view.update(visual, |view, cx| view.reload(cx));
    settle(visual);
    assert!(visual.debug_bounds("replication-map-problems").is_none(), "matching increments raise no flag");
    assert!(visual.debug_bounds("replication-problems-empty").is_some(), "the log empty message shows");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn the_box_splits_into_two_fixed_columns_in_a_landscape_window(cx: &mut TestAppContext) {
    // A temp store with a saved two-node group: no run needed, the tab strip renders
    // with its empty messages.
    let dir = std::env::temp_dir().join(format!("tablex-columns-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    let second_id = uuid::Uuid::new_v4();
    let body = GroupBody {
        nodes: vec![
            NodeRef { connection_id: OA_PG.to_string(), database: "warehouse".into(), admin_connection_id: None, advertised: None, initialize: false },
            NodeRef { connection_id: second_id.to_string(), database: "warehouse".into(), admin_connection_id: None, advertised: None, initialize: false },
        ],
        topology: Topology::FullMesh,
        pairs: Vec::new(),
        conflict_policy: ConflictPolicy::DisjointOwnership,
    };
    engine_storage::replication::save(
        &db,
        &engine_storage::replication::GroupRecord {
            id: "g1".into(),
            name: "warehouse mesh".into(),
            family: ConnectionKind::Postgres.driver_id().to_owned(),
            body_json: body_json(None, &body),
            created_at: 1.0,
            updated_at: 1.0,
        },
    )
    .expect("the group saves");
    let (app, visual) = rig(cx, vec![clean_health_node(), clean_health_node()]);
    push_second(&app, visual, second_id);
    visual.update(|window, cx| app.update(cx, |this, cx| this.open_replication_groups(window, cx)));
    settle(visual);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    view.update(visual, |view, cx| {
        view.db = db.clone();
        view.reload(cx);
    });
    settle(visual);
    wait_until(visual, "the map boxes to render", |visual| visual.debug_bounds("replication-map-node-0").is_some());
    // The 1280x1200 test window is landscape: two columns, the diagram left and the
    // tabbed area right.
    let diagram = visual.debug_bounds("replication-map-diagram-col").expect("the diagram column");
    let table = visual.debug_bounds("replication-map-table-col").expect("the table column");
    assert!(
        f32::from(table.origin.x) >= f32::from(diagram.origin.x) + f32::from(diagram.size.width) - 1.0,
        "landscape: the tabbed column sits right of the diagram ({diagram:?} vs {table:?})"
    );
    // The tab area fills the column height instead of capping and scrolling early.
    let empty = visual.debug_bounds("replication-problems-empty").expect("the log empty message");
    assert!(f32::from(empty.size.height) > 400.0, "landscape: the tab area fills the column height ({empty:?})");
    // Switching tabs moves nothing: the table column keeps its fixed width.
    let before = visual.debug_bounds("replication-map-table-col").expect("the table column");
    oa_click(visual, "replication-box-tab-listing");
    settle(visual);
    let after = visual.debug_bounds("replication-map-table-col").expect("the table column");
    assert_eq!(f32::from(before.origin.x), f32::from(after.origin.x), "switching tabs does not move the column");
    assert_eq!(f32::from(before.size.width), f32::from(after.size.width), "switching tabs does not resize the column");
    assert_eq!(f32::from(after.size.width), 420.0, "the fixed column width");
    // A narrow landscape box keeps the stacked layout: the fixed column would leave
    // the diagram too small.
    visual.simulate_resize(gpui::size(gpui::px(700.0), gpui::px(600.0)));
    settle(visual);
    let diagram = visual.debug_bounds("replication-map-diagram-col").expect("the diagram column");
    let table = visual.debug_bounds("replication-map-table-col").expect("the table column");
    assert!(
        f32::from(table.origin.y) >= f32::from(diagram.origin.y) + f32::from(diagram.size.height) - 1.0,
        "narrow landscape: the tabbed area stacks below the diagram ({diagram:?} vs {table:?})"
    );
    // A portrait window stacks the tabbed area below the diagram.
    visual.simulate_resize(gpui::size(gpui::px(1000.0), gpui::px(1300.0)));
    settle(visual);
    let diagram = visual.debug_bounds("replication-map-diagram-col").expect("the diagram column");
    let table = visual.debug_bounds("replication-map-table-col").expect("the table column");
    assert!(
        f32::from(table.origin.y) >= f32::from(diagram.origin.y) + f32::from(diagram.size.height) - 1.0,
        "portrait: the tabbed area stacks below the diagram ({diagram:?} vs {table:?})"
    );
    // The capped portrait area still renders its tab content.
    oa_click(visual, "replication-box-tab-listing");
    settle(visual);
    let empty = visual.debug_bounds("replication-objects-empty").expect("the listing empty message");
    assert!(visual.debug_bounds("replication-objects-empty").is_some(), "the portrait area renders the empty message");
    assert!(f32::from(empty.size.height) < 100.0, "portrait: the tab area stays capped ({empty:?})");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn the_toolbar_replication_button_opens_the_central_page(cx: &mut TestAppContext) {
    // Opening the page reads only the store, so no session is needed; one spare node
    // keeps the rig's session factory total if anything ever asks.
    let (app, visual) = rig(cx, vec![mesh_node()]);
    assert!(visual.debug_bounds("global-replication").is_some(), "the toolbar button is drawn");
    oa_click(visual, "global-replication");
    settle(visual);
    assert!(
        app.read_with(visual, |this, _| this.workspace.tabs().iter().any(|tab| tab.kind == TabKind::ReplicationGroups)),
        "the central page tab opened"
    );
    assert!(app.read_with(visual, |this, _| this.replication_groups.view.is_some()), "the page's view exists");
    assert!(visual.debug_bounds("replication-groups-view").is_some(), "the page is drawn");
}

// ---- Auto-open: a closed connection is opened for the replication reads ----------------

/// The scripted answers of one node for the health, discovery and fact reads alike.
fn auto_open_node(host: &str, port: &str, system: &str) -> NodeState {
    scripted(vec![
        ("pg_publication", vec![]),
        ("subname FROM pg_subscription", vec![]),
        ("inet_server_addr", vec![row(&["warehouse", "db_owner", "PostgreSQL 16.4", host, port])]),
        ("pg_control_system()", vec![row(&[system])]),
        ("subdisableonerr", vec![]),
        ("latest_end_lsn", vec![]),
        ("pg_stat_subscription_stats", vec![]),
        ("restart_lsn", vec![]),
        ("pg_replication_origin_status", vec![]),
        ("pg_sequences", vec![]),
        ("subslotname FROM", vec![]),
        ("subconninfo", vec![]),
        ("pg_stat_replication", vec![]),
        ("server_version_num", vec![row(&["160004"])]),
        ("pg_roles", vec![row(&["db_owner", "t", "f", "f", "f", "t", "t", "f", "-1", "infinity"])]),
        ("pg_has_role", vec![row(&["t"])]),
        ("has_database_privilege", vec![row(&["warehouse", "t"])]),
        ("SHOW wal_level", vec![row(&["logical"])]),
        ("has_table_privilege", vec![]),
        ("pg_get_userbyid", vec![]),
    ])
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


#[gpui::test]
fn a_seeded_detect_pre_ticks_the_group_peers_and_waits_for_closed_connections(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    // Spares keep the rig's session factory total whatever opens first; the test
    // asserts the wait and the run, not the edges.
    let (app, visual) = rig(
        cx,
        vec![
            auto_open_node("10.0.0.1", "5432", "111"),
            auto_open_node("10.0.0.1", "5432", "111"),
            auto_open_node("10.0.0.2", "5433", "222"),
            auto_open_node("10.0.0.2", "5433", "222"),
        ],
    );
    push_second(&app, visual, second_id);
    // A temp store with a saved group of the two connections: the seeding pre-ticks the
    // peers, so the scan runs without a manual tick.
    let dir = std::env::temp_dir().join(format!("tablex-seed-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    let body = GroupBody {
        nodes: vec![
            NodeRef { connection_id: OA_PG.to_string(), database: "warehouse".into(), admin_connection_id: None, advertised: None, initialize: false },
            NodeRef { connection_id: second_id.to_string(), database: "warehouse".into(), admin_connection_id: None, advertised: None, initialize: false },
        ],
        topology: Topology::FullMesh,
        pairs: Vec::new(),
        conflict_policy: ConflictPolicy::DisjointOwnership,
    };
    engine_storage::replication::save(
        &db,
        &engine_storage::replication::GroupRecord {
            id: "g1".into(),
            name: "warehouse mesh".into(),
            family: ConnectionKind::Postgres.driver_id().to_owned(),
            body_json: body_json(None, &body),
            created_at: 0.0,
            updated_at: 0.0,
        },
    )
    .expect("the group saves");
    visual.update(|window, cx| app.update(cx, |this, cx| this.open_replication_groups(window, cx)));
    settle(visual);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    view.update(visual, |view, cx| {
        view.db = db.clone();
        view.reload(cx);
    });
    settle(visual);
    // Every connection reads as closed: the menu still offers Replication, and the page
    // opens instead of refusing — the seeded scan waits for the connections.
    set_connected(&app, visual, false);
    let connection = NavigatorNodeId::Connection { connection: OA_PG.into() };
    oa_menu_on(&app, visual, &connection, "connection-menu-replication");
    settle(visual);
    assert!(
        view.read_with(visual, |view, _| view.targets.iter().filter(|target| target.checked).count() >= 2),
        "the group peers are pre-ticked"
    );
    wait_until(visual, "the page waits for the connections", |visual| view.read_with(visual, |view, _| view.pending.is_some()));
    assert!(view.read_with(visual, |view, _| view.detection.is_none()), "nothing read while closed");
    let notice = view.read_with(visual, |view, _| view.notice.clone());
    assert!(notice.as_deref().is_some_and(|text| text.contains("Opening")), "{notice:?}");
    // The connections answer: the root's fan-out runs the deferred scan.
    set_connected(&app, visual, true);
    app.update(visual, |this, cx| this.replication_connection_came_up(OA_PG, cx));
    app.update(visual, |this, cx| this.replication_connection_came_up(&second_id.to_string(), cx));
    settle(visual);
    wait_until(visual, "the deferred detect", |visual| view.read_with(visual, |view, _| view.detection.is_some()));
    assert!(view.read_with(visual, |view, _| view.pending.is_none()), "nothing waits any more");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn a_detect_waits_for_every_closed_connection_and_runs_when_they_answer(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    let (app, visual) = rig(
        cx,
        vec![
            auto_open_node("10.0.0.1", "5432", "111"),
            auto_open_node("10.0.0.1", "5432", "111"),
            auto_open_node("10.0.0.2", "5433", "222"),
            auto_open_node("10.0.0.2", "5433", "222"),
        ],
    );
    push_second(&app, visual, second_id);
    // The page on a temp store, then the menu seeds the detection from the fixture.
    let dir = std::env::temp_dir().join(format!("tablex-detect-wait-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    visual.update(|window, cx| app.update(cx, |this, cx| this.open_replication_groups(window, cx)));
    settle(visual);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    view.update(visual, |view, cx| {
        view.db = db.clone();
        view.reload(cx);
    });
    settle(visual);
    let connection = NavigatorNodeId::Connection { connection: OA_PG.into() };
    oa_menu_on(&app, visual, &connection, "connection-menu-replication");
    settle(visual);
    // Check the second connection: two checked targets scan.
    let index = view.read_with(visual, |view, _| {
        view.targets.iter().position(|target| target.connection_id == second_id.to_string()).expect("the second connection is a target")
    });
    view.update(visual, |view, cx| view.toggle_target(index, true, cx));
    // Both connections read as closed: the detect waits for the two of them.
    set_connected(&app, visual, false);
    oa_click(visual, "replication-run-detect");
    settle(visual);
    assert!(view.read_with(visual, |view, _| view.detection.is_none()), "nothing read while closed");
    assert!(view.read_with(visual, |view, _| view.pending.is_some()), "the detect waits");
    // One answers: the other is still missing, so nothing runs yet.
    set_connected(&app, visual, true);
    app.update(visual, |this, cx| this.replication_connection_came_up(OA_PG, cx));
    settle(visual);
    assert!(view.read_with(visual, |view, _| view.detection.is_none()), "the second connection is still missing");
    assert!(view.read_with(visual, |view, _| view.pending.is_some()), "it still waits");
    // The second answers: the detect runs on both.
    app.update(visual, |this, cx| this.replication_connection_came_up(&second_id.to_string(), cx));
    settle(visual);
    wait_until(visual, "the deferred detect", |visual| view.read_with(visual, |view, _| view.detection.is_some()));
    assert!(view.read_with(visual, |view, _| view.pending.is_none()), "nothing waits any more");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn a_failed_open_tells_the_waiting_action_why(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    let (app, visual) = rig(cx, vec![auto_open_node("10.0.0.1", "5432", "111"), auto_open_node("10.0.0.1", "5432", "111")]);
    push_second(&app, visual, second_id);
    let dir = std::env::temp_dir().join(format!("tablex-failed-open-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    visual.update(|window, cx| app.update(cx, |this, cx| this.open_replication_groups(window, cx)));
    settle(visual);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    view.update(visual, |view, cx| {
        view.db = db.clone();
        view.reload(cx);
    });
    settle(visual);
    let connection = NavigatorNodeId::Connection { connection: OA_PG.into() };
    oa_menu_on(&app, visual, &connection, "connection-menu-replication");
    settle(visual);
    let index = view.read_with(visual, |view, _| {
        view.targets.iter().position(|target| target.connection_id == second_id.to_string()).expect("the second connection is a target")
    });
    view.update(visual, |view, cx| view.toggle_target(index, true, cx));
    set_connected(&app, visual, false);
    oa_click(visual, "replication-run-detect");
    settle(visual);
    assert!(view.read_with(visual, |view, _| view.pending.is_some()), "the detect waits");
    // The connect fails terminally: the waiting action stops and says why.
    app.update(visual, |this, cx| this.replication_connect_failed(OA_PG, "the server refused the password", cx));
    settle(visual);
    assert!(view.read_with(visual, |view, _| view.pending.is_none()), "it stops waiting");
    assert!(view.read_with(visual, |view, _| view.detection.is_none()), "nothing ran");
    let notice = view.read_with(visual, |view, _| view.notice.clone());
    assert!(notice.as_deref().is_some_and(|text| text.contains("refused the password")), "{notice:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn selecting_a_group_opens_its_nodes_and_check_now_waits_for_them(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    let (app, visual) = rig(cx, vec![mesh_node(), mesh_node()]);
    push_second(&app, visual, second_id);
    visual.update(|window, cx| app.update(cx, |this, cx| this.open_replication_groups(window, cx)));
    settle(visual);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    // A saved group directly in a temp store, then the page reloads it.
    let dir = std::env::temp_dir().join(format!("tablex-auto-open-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    let body = GroupBody {
        nodes: vec![
            NodeRef { connection_id: OA_PG.to_string(), database: "warehouse".into(), admin_connection_id: None, advertised: None, initialize: false },
            NodeRef { connection_id: second_id.to_string(), database: "warehouse".into(), admin_connection_id: None, advertised: None, initialize: false },
        ],
        topology: Topology::FullMesh,
        pairs: Vec::new(),
        conflict_policy: ConflictPolicy::DisjointOwnership,
    };
    let record = engine_storage::replication::GroupRecord {
        id: uuid::Uuid::new_v4().to_string(),
        name: "warehouse mesh".into(),
        family: ConnectionKind::Postgres.driver_id().to_owned(),
        body_json: body_json(None, &body),
        created_at: 0.0,
        updated_at: 0.0,
    };
    engine_storage::replication::save(&db, &record).expect("the group saves");
    view.update(visual, |view, _| view.db = db.clone());
    view.update(visual, |view, cx| view.reload(cx));
    settle(visual);
    // The connected test records what it is asked, and answers closed.
    let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let asked2 = std::sync::Arc::clone(&asked);
    app.update(visual, |this, _| {
        this.connected_override = Some(std::sync::Arc::new(move |connection: &str| {
            asked2.lock().unwrap().push(connection.to_string());
            false
        }));
    });
    // Selecting the group opens its nodes' connections.
    oa_click(visual, "replication-groups-row");
    settle(visual);
    assert_eq!(view.read_with(visual, |view, _| view.selected.clone()), Some(record.id.clone()), "the row selects");
    {
        let asked = asked.lock().unwrap();
        assert!(asked.iter().any(|connection| connection == OA_PG), "the tab's connection was opened: {asked:?}");
        assert!(asked.iter().any(|connection| connection == &second_id.to_string()), "the second connection was opened: {asked:?}");
    }
    // Check now waits for the closed nodes instead of failing on them.
    oa_click(visual, "replication-map-check");
    settle(visual);
    assert!(view.read_with(visual, |view, _| view.pending.is_some()), "the check waits");
    assert!(view.read_with(visual, |view, _| view.runs.is_empty()), "nothing read while closed");
    // Both answer: the run goes through and lands in the group's history.
    set_connected(&app, visual, true);
    app.update(visual, |this, cx| this.replication_connection_came_up(OA_PG, cx));
    app.update(visual, |this, cx| this.replication_connection_came_up(&second_id.to_string(), cx));
    settle(visual);
    wait_until(visual, "the deferred check", |visual| view.read_with(visual, |view, _| view.runs.contains_key(&record.id)));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn a_group_is_deleted_from_the_central_page_after_the_confirm(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    let (app, visual) = rig(cx, vec![mesh_node()]);
    push_second(&app, visual, second_id);
    visual.update(|window, cx| app.update(cx, |this, cx| this.open_replication_groups(window, cx)));
    settle(visual);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    let dir = std::env::temp_dir().join(format!("tablex-group-delete-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    let body = GroupBody {
        nodes: vec![
            NodeRef { connection_id: OA_PG.to_string(), database: "warehouse".into(), admin_connection_id: None, advertised: None, initialize: false },
            NodeRef { connection_id: second_id.to_string(), database: "warehouse".into(), admin_connection_id: None, advertised: None, initialize: false },
        ],
        topology: Topology::FullMesh,
        pairs: Vec::new(),
        conflict_policy: ConflictPolicy::DisjointOwnership,
    };
    let record = engine_storage::replication::GroupRecord {
        id: uuid::Uuid::new_v4().to_string(),
        name: "warehouse mesh".into(),
        family: ConnectionKind::Postgres.driver_id().to_owned(),
        body_json: body_json(None, &body),
        created_at: 0.0,
        updated_at: 0.0,
    };
    engine_storage::replication::save(&db, &record).expect("the group saves");
    view.update(visual, |view, _| view.db = db.clone());
    view.update(visual, |view, cx| view.reload(cx));
    settle(visual);
    // Select the group first, so the delete also clears the selection.
    oa_click(visual, "replication-groups-row");
    settle(visual);
    // The trash button shows the confirm row; nothing is deleted yet.
    oa_click(visual, "replication-group-delete");
    settle(visual);
    assert!(visual.debug_bounds("replication-group-delete-confirm").is_some(), "the confirm row shows");
    assert_eq!(engine_storage::replication::list(&db).expect("the store reads").len(), 1, "nothing deleted before the confirm");
    // Cancel keeps the group.
    oa_click(visual, "replication-group-delete-no");
    settle(visual);
    assert!(visual.debug_bounds("replication-group-delete-confirm").is_none(), "the confirm row hides");
    assert_eq!(engine_storage::replication::list(&db).expect("the store reads").len(), 1, "the cancel kept the group");
    // The confirm deletes the group and its history, and clears the selection.
    oa_click(visual, "replication-group-delete");
    settle(visual);
    oa_click(visual, "replication-group-delete-yes");
    settle(visual);
    assert!(engine_storage::replication::list(&db).expect("the store reads").is_empty(), "the group is deleted");
    assert!(view.read_with(visual, |view, _| view.rows.is_empty()), "the list is empty");
    assert!(view.read_with(visual, |view, _| view.selected.is_none()), "the selection is cleared");
    std::fs::remove_dir_all(&dir).unwrap();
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
        .replication_health()
        .expect("the driver advertises replication.health")
        .expect("the health reads");
    let health = node_health_from_driver(reply).expect("the reply parses");
    assert!(!health.identity.database.is_empty(), "the identity comes from the server: {health:?}");
    assert!(health.identity.version.contains("PostgreSQL"), "{health:?}");
    println!("{health:?}");
}

/// The discovery adapter reads the node snapshot through the driver's
/// `replication.discovery` export on a real connection (set TABLEX_TEST_PG_URI, for
/// example the replication-mesh pg2). Ignored like the other dylib tests.
#[test]
#[ignore]
fn the_discovery_adapter_calls_the_driver_export() {
    use crate::app::accounts::DriverCatalog;
    use crate::app::replication_group::discover::snapshot_from_driver;

    let uri = std::env::var("TABLEX_TEST_PG_URI").expect("set TABLEX_TEST_PG_URI (for example the replication-mesh pg2)");
    let path = crate::sql_ddl::live::dylib("dbengine-postgres", "dbengine_postgres", &["abi-v2"]);
    let handle = engine_driver_host::DriverLoader.load(&path).expect("load the PostgreSQL driver");
    let session = handle.connect(&serde_json::json!({ "uri": uri }).to_string()).expect("connect");
    let catalog = DriverCatalog::of_session_on(session, handle);
    let database = uri.rsplit('/').next().unwrap_or_default().to_string();
    let request = serde_json::json!({
        "node": { "connection_id": "live", "database": database },
        "configured_host": "127.0.0.1",
    });
    let reply = catalog
        .replication_discover(&request)
        .expect("the driver advertises replication.discovery")
        .expect("the discovery scan");
    let mut notes = Vec::new();
    let snapshot = snapshot_from_driver(reply, &mut notes).expect("the reply parses");
    assert_eq!(snapshot.node.database, database, "the node identity echoes back: {snapshot:?}");
    assert_eq!(snapshot.node.connection_id, "live", "{snapshot:?}");
    assert_eq!(snapshot.configured_host.as_deref(), Some("127.0.0.1"), "{snapshot:?}");
    println!("{snapshot:?}");
    println!("notes: {notes:?}");
}

