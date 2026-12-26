// The central Replication groups page: the real tab opened against a scripted
// PostgreSQL (a fake session that answers each constant read), the detection seeded
// from a connection's menu, the status map and its health runs, and the save of a
// detected group into a temp store. Read-only: no test writes to a server.

use crate::app::dashboard::{DashSession, Injected};
use crate::app::replication_group::checks;
use crate::app::replication_group::model::{body_json, ConflictPolicy, Group, GroupBody, NodeRef, Topology};
use crate::app::replication_group::DISCOVERY_DRAFT_ID;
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
            receivers: self.rows(discover::RECEIVERS_SQL),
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
    NodeRef {
        connection_id: connection.to_owned(),
        database: "warehouse".into(),
        admin_connection_id: None,
        advertised: None,
        initialize: false,
    }
}

fn save_mesh(db: &std::path::Path, id: &str, name: &str, nodes: Vec<NodeRef>) {
    let body = GroupBody {
        nodes,
        topology: Topology::FullMesh,
        pairs: Vec::new(),
        conflict_policy: ConflictPolicy::DisjointOwnership,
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


#[gpui::test]
fn the_menu_opens_the_central_page_with_the_live_discovery_seeded(cx: &mut TestAppContext) {
    // One spare node keeps the rig's session factory total: the seeded scan reads the
    // seed's snapshot once, and no candidate answers.
    let (app, visual) = rig(cx, vec![mesh_node()]);
    let connection = NavigatorNodeId::Connection { connection: OA_PG.into() };
    assert!(menu_has(&app, visual, &connection, "connection-menu-replication"));
    oa_menu_on(&app, visual, &connection, "connection-menu-replication");
    settle(visual);
    // The central page opens, one singleton tab, its live discovery seeded from the
    // connection and running on its own — no detect click anywhere.
    assert_eq!(app.read_with(visual, |this, _| this.workspace.tabs().iter().filter(|tab| tab.kind == TabKind::ReplicationGroups).count()), 1);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    assert!(
        view.read_with(visual, |view, _| view.live.as_ref().is_some_and(|live| live.seed == OA_PG)),
        "the live view is seeded from the connection"
    );
    wait_until(visual, "the seeded scan to finish", |visual| {
        view.read_with(visual, |view, _| view.live.as_ref().is_some_and(|live| live.detection.is_some()))
    });
    wait_until(visual, "the live map to render", |visual| visual.debug_bounds("replication-map-node-0").is_some());
    for selector in ["replication-discover", "replication-live-dismiss", "replication-group-name", "replication-save"] {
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
fn the_discovery_finds_the_mesh_between_two_connections_and_saves_the_group(cx: &mut TestAppContext) {
    // The seeded connection (the Postgres fixture, database `warehouse`) and a second
    // fixture connection, each subscribing to the other with the other's conninfo.
    let second_id = uuid::Uuid::new_v4();
    let a = scripted(vec![
        ("pg_publication", vec![row(&["cx_pub", "t", "0"])]),
        ("subname FROM pg_subscription", vec![]),
        ("current_database()", vec![row(&["warehouse", "db_owner", "PostgreSQL 16.4", "10.0.0.1", "5432"])]),
        ("pg_control_system()", vec![row(&["111"])]),
        ("subslotname FROM", vec![row(&["a_from_b", "t", "none", "a_slot"])]),
        ("subconninfo", vec![row(&["a_from_b", "host=127.0.0.1 port=5433 dbname=warehouse user=db_owner"])]),
        ("pg_stat_replication", vec![]),
    ]);
    let b = scripted(vec![
        ("pg_publication", vec![row(&["cx_pub", "t", "0"])]),
        ("subname FROM pg_subscription", vec![]),
        ("current_database()", vec![row(&["warehouse", "db_owner", "PostgreSQL 16.4", "10.0.0.2", "5433"])]),
        ("pg_control_system()", vec![row(&["222"])]),
        ("subslotname FROM", vec![row(&["b_from_a", "t", "none", "b_slot"])]),
        ("subconninfo", vec![row(&["b_from_a", "host=fixture.invalid port=5432 dbname=warehouse user=db_owner"])]),
        ("pg_stat_replication", vec![]),
    ]);
    // The scan reads the seed first, then the candidate its conninfo named.
    let (app, visual) = rig(cx, vec![a.clone(), b.clone()]);
    push_second(&app, visual, second_id);
    // The page on a temp store (never the user's database): the save writes it.
    let dir = std::env::temp_dir().join(format!("tablex-replication-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    open_on_store(&app, visual, &db);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    // The menu seeds the live discovery: the seed's snapshot names the second
    // connection in its subscription conninfo, so the scan reads it and matches.
    let connection = NavigatorNodeId::Connection { connection: OA_PG.into() };
    oa_menu_on(&app, visual, &connection, "connection-menu-replication");
    wait_until(visual, "the discovery to finish", |visual| {
        view.read_with(visual, |view, _| view.live.as_ref().is_some_and(|live| live.detection.is_some()))
    });
    settle(visual);
    let detection = view.read_with(visual, |view, _| view.live.as_ref().and_then(|live| live.detection.clone()).expect("a run"));
    assert_eq!(detection.edges.len(), 2, "{detection:?}");
    assert_eq!(detection.topology, Some(Topology::FullMesh));
    assert!(detection.unmatched.is_empty(), "{:?}", detection.unmatched);
    assert!(detection.unknown.is_empty(), "{:?}", detection.unknown);
    assert!(view.read_with(visual, |view, _| view.draft.is_some()), "a new detection becomes an unsaved draft");
    assert_eq!(view.read_with(visual, |view, _| view.selected.clone()), Some(DISCOVERY_DRAFT_ID.to_owned()));
    let draft_row = NavigatorNodeId::cluster(DISCOVERY_DRAFT_ID);
    assert!(app.read_with(visual, |this, _| this.navigator.visible_index(&draft_row)).is_some(), "the draft has a temporary sidebar row");
    assert!(app.read_with(visual, |this, _| this.navigator.cluster(DISCOVERY_DRAFT_ID).is_some_and(|cluster| cluster.temporary)));
    for selector in ["replication-map-node-0", "replication-map-node-1", "replication-group-name", "replication-save", "replication-live-dismiss"] {
        assert!(visual.debug_bounds(selector).is_some(), "{selector}");
    }
    assert!(visual.debug_bounds("replication-box-tab-log").is_none(), "the draft uses the slim cluster page");
    let first_member = NavigatorNodeId::cluster_member(DISCOVERY_DRAFT_ID, OA_PG, "warehouse");
    let second_member = NavigatorNodeId::cluster_member(DISCOVERY_DRAFT_ID, &second_id.to_string(), "warehouse");
    let first_link = NavigatorNodeId::cluster_link(DISCOVERY_DRAFT_ID, OA_PG, "warehouse", None, &second_id.to_string(), "warehouse", "b_from_a");
    let second_link = NavigatorNodeId::cluster_link(DISCOVERY_DRAFT_ID, &second_id.to_string(), "warehouse", None, OA_PG, "warehouse", "a_from_b");
    let first_publication = NavigatorNodeId::cluster_publication(DISCOVERY_DRAFT_ID, OA_PG, "warehouse", "cx_pub");
    let second_publication = NavigatorNodeId::cluster_publication(DISCOVERY_DRAFT_ID, &second_id.to_string(), "warehouse", "cx_pub");
    app.update(visual, |this, _| {
        this.navigator.set_connections(this.saved_connections.clone());
        this.navigator.toggle_cluster_branch(&draft_row);
        this.navigator.toggle_cluster_branch(&first_member);
        this.navigator.toggle_cluster_branch(&second_member);
    });
    settle(visual);
    assert!(app.read_with(visual, |this, _| this.navigator.visible_index(&first_publication)).is_some(), "the draft shows the first publication");
    assert!(app.read_with(visual, |this, _| this.navigator.visible_index(&second_publication)).is_some(), "the draft shows the reverse publication");
    assert!(app.read_with(visual, |this, _| this.navigator.visible_index(&first_link)).is_some(), "the draft shows the first discovered subscription");
    assert!(app.read_with(visual, |this, _| this.navigator.visible_index(&second_link)).is_some(), "the draft shows the reverse subscription");
    assert!(app.read_with(visual, |this, _| {
        this.navigator.visible_rows().into_iter().find(|row| row.id == first_link).is_some_and(|row| row.disabled)
    }), "a discovery-only relation stays grey until its publication is confirmed");
    // Name the mesh and save it: it becomes the named group, listed and selected.
    type_group_name(visual, "warehouse mesh");
    assert_eq!(
        app.read_with(visual, |this, _| this.navigator.cluster(DISCOVERY_DRAFT_ID).map(|cluster| cluster.name.clone())),
        Some("warehouse mesh".into()),
        "the input names the temporary sidebar row"
    );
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
    assert!(view.read_with(visual, |view, _| view.live.is_none()), "the live view gives way to the named group");
    assert!(view.read_with(visual, |view, _| view.selected.is_some()), "the new group is selected");
    let notice = view.read_with(visual, |view, _| view.notice.clone());
    assert!(notice.as_deref().is_some_and(|text| text.contains("saved")), "{notice:?}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn discovery_adopts_a_named_mesh_and_refreshes_missing_pubsub(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    let second = second_id.to_string();
    let (a, b) = discovery_health_pair();
    // Discovery, the adopted health run and the sidebar refresh each open sessions.
    let (app, visual) = rig(cx, vec![a.clone(), b.clone(), a.clone(), b.clone(), a.clone(), b.clone(), a, b]);
    push_second(&app, visual, second_id);
    let dir = std::env::temp_dir().join(format!("tablex-discovery-refresh-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    save_mesh(&db, "g1", "warehouse mesh", vec![warehouse_node(OA_PG), warehouse_node(&second)]);
    open_on_store(&app, visual, &db);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    let connection = NavigatorNodeId::Connection { connection: OA_PG.into() };
    oa_menu_on(&app, visual, &connection, "connection-menu-replication");
    wait_until(visual, "the named mesh adoption", |visual| {
        view.read_with(visual, |view, _| view.notice.as_deref().is_some_and(|notice| notice.contains("Already saved")))
    });
    wait_until(visual, "the adopted mesh health refresh", |visual| {
        view.read_with(visual, |view, _| view.runs.contains_key("g1"))
    });
    let first_publication = NavigatorNodeId::cluster_publication("g1", OA_PG, "warehouse", "cx_pub");
    let second_publication = NavigatorNodeId::cluster_publication("g1", &second, "warehouse", "cx_pub");
    wait_until(visual, "the adopted mesh sidebar pub/sub refresh", |visual| {
        app.read_with(visual, |this, _| {
            this.navigator.table_item(&first_publication).is_some() && this.navigator.table_item(&second_publication).is_some()
        })
    });
    assert!(view.read_with(visual, |view, _| view.live.is_none()), "the duplicate live mesh is skipped");
    assert_eq!(view.read_with(visual, |view, _| view.selected.clone()), Some("g1".into()));
    assert_eq!(engine_storage::replication::list(&db).expect("the groups read").len(), 1, "no duplicate named mesh");
    let runs = engine_storage::replication::runs(&db, "g1").expect("the refresh history reads");
    assert_eq!(runs.len(), 1, "the missing history gains one health refresh: {runs:?}");
    assert_eq!(runs[0].kind, "health");
    assert!(runs[0].result_json.contains("a_from_b") && runs[0].result_json.contains("b_from_a"), "{}", runs[0].result_json);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn discovery_skips_an_identical_named_mesh_across_credential_variants(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    let variant_id = uuid::Uuid::new_v4();
    let second = second_id.to_string();
    let variant = variant_id.to_string();
    let (a, b) = discovery_health_pair();
    let (app, visual) = rig(cx, vec![a, b]);
    push_second(&app, visual, second_id);
    push_first_variant(&app, visual, variant_id);
    let dir = std::env::temp_dir().join(format!("tablex-discovery-variant-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    save_mesh(&db, "g1", "warehouse mesh", vec![warehouse_node(&variant), warehouse_node(&second)]);
    record_discovery_run(&db, "g1", &variant, &second, "a_from_b");
    open_on_store(&app, visual, &db);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));

    let variant_row = NavigatorNodeId::Connection { connection: variant.clone() };
    app.update(visual, |this, _| {
        assert!(this.navigator.select_visible(&variant_row, false, false), "the variant row is visible");
    });
    assert!(app.read_with(visual, |this, _| this.replication_targets().iter().any(|target| target.connection_id == variant)), "the variant is a replication target");
    assert_eq!(app.read_with(visual, |this, _| this.replication_discovery_seed()), Some(variant.clone()), "the exact selected credential seeds discovery");
    let cluster_row = NavigatorNodeId::cluster("g1");
    app.update(visual, |this, _| {
        this.navigator.select_visible(&cluster_row, false, false);
    });
    assert_eq!(app.read_with(visual, |this, _| this.replication_discovery_seed()), Some(variant.clone()), "a named mesh keeps its stored member variant");

    // Discover through the other credential. Endpoint matching must still recognize
    // the named mesh, and identical recorded pub/sub needs no second health run.
    let connection = NavigatorNodeId::Connection { connection: OA_PG.into() };
    app.update(visual, |this, _| {
        this.navigator.select_visible(&connection, false, false);
    });
    oa_menu_on(&app, visual, &connection, "connection-menu-replication");
    wait_until(visual, "the identical named mesh adoption", |visual| {
        view.read_with(visual, |view, _| view.notice.as_deref().is_some_and(|notice| notice.contains("Already saved")))
    });
    assert!(view.read_with(visual, |view, _| view.live.is_none()), "the duplicate live mesh is skipped");
    assert_eq!(view.read_with(visual, |view, _| view.selected.clone()), Some("g1".into()));
    assert_eq!(engine_storage::replication::list(&db).expect("the groups read").len(), 1);
    assert_eq!(engine_storage::replication::runs(&db, "g1").expect("the history reads").len(), 1, "fresh identical pub/sub is not refreshed again");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn discovery_uses_conninfo_user_to_adopt_the_admin_named_mesh(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    let second_admin_id = uuid::Uuid::new_v4();
    let first_admin_id = uuid::Uuid::new_v4();
    let second_admin = second_admin_id.to_string();
    let first_admin = first_admin_id.to_string();
    let (admin_a, admin_b) = discovery_admin_pair();
    let normal_a = auto_open_node("10.0.0.1", "5432", "111");
    let normal_b = auto_open_node("10.0.0.2", "5433", "222");
    let (app, visual) = rig(cx, vec![admin_a, admin_b, normal_a.clone(), normal_b.clone()]);
    push_second(&app, visual, second_id);
    push_second_variant(&app, visual, second_admin_id);
    push_first_variant(&app, visual, first_admin_id);
    let dir = std::env::temp_dir().join(format!("tablex-discovery-admin-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    save_mesh(&db, "g1", "warehouse mesh", vec![warehouse_node(&first_admin), warehouse_node(&second_admin)]);
    record_discovery_run(&db, "g1", &first_admin, &second_admin, "a_from_b");
    open_on_store(&app, visual, &db);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    let cluster_row = NavigatorNodeId::cluster("g1");
    app.update(visual, |this, _| {
        assert!(this.navigator.select_visible(&cluster_row, false, false));
    });
    assert_eq!(
        app.read_with(visual, |this, _| this.replication_discovery_members()),
        Some(std::collections::BTreeSet::from([first_admin.clone(), second_admin.clone()])),
        "named discovery is scoped to the stored admin members"
    );
    assert_eq!(app.read_with(visual, |this, _| this.replication_discovery_seed()), Some(first_admin.clone()));
    // The central page still displays g1, but the sidebar now has an ordinary
    // connection selected. The page's Discover action must keep g1's admin scope.
    let ordinary_row = NavigatorNodeId::Connection { connection: OA_PG.into() };
    app.update(visual, |this, _| {
        assert!(this.navigator.select_visible(&ordinary_row, false, false));
    });
    assert_eq!(app.read_with(visual, |this, _| this.replication_discovery_members()), None);
    oa_click(visual, "replication-discover");
    wait_until(visual, "the admin named mesh adoption", |visual| {
        view.read_with(visual, |view, _| view.notice.as_deref().is_some_and(|notice| notice.contains("Already saved")))
    });
    assert!(normal_a.lock().unwrap().statements.is_empty(), "the normal variant is outside the named admin scope");
    assert!(normal_b.lock().unwrap().statements.is_empty(), "the normal peer is outside the named admin scope");
    assert!(view.read_with(visual, |view, _| view.live.is_none()), "no mixed-credential live mesh remains");
    assert_eq!(engine_storage::replication::list(&db).expect("the groups read").len(), 1);
    assert_eq!(engine_storage::replication::runs(&db, "g1").expect("the history reads").len(), 1);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn discovery_from_closed_named_cluster_keeps_the_saved_page_and_uses_only_admin_members(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    let second_admin_id = uuid::Uuid::new_v4();
    let first_admin_id = uuid::Uuid::new_v4();
    let second_admin = second_admin_id.to_string();
    let first_admin = first_admin_id.to_string();
    let (admin_a, admin_b) = discovery_admin_pair();
    let normal_a = auto_open_node("10.0.0.1", "5432", "111");
    let normal_b = auto_open_node("10.0.0.2", "5433", "222");
    let (app, visual) = rig(cx, vec![admin_a, admin_b, normal_a.clone(), normal_b.clone()]);
    push_second(&app, visual, second_id);
    push_second_variant(&app, visual, second_admin_id);
    push_first_variant(&app, visual, first_admin_id);
    let dir = std::env::temp_dir().join(format!("tablex-discovery-closed-admin-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    save_mesh(&db, "g1", "warehouse mesh", vec![warehouse_node(&first_admin), warehouse_node(&second_admin)]);
    record_discovery_run(&db, "g1", &first_admin, &second_admin, "a_from_b");
    open_on_store(&app, visual, &db);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    let cluster_row = NavigatorNodeId::cluster("g1");
    app.update(visual, |this, _| {
        assert!(this.navigator.select_visible(&cluster_row, false, false));
    });
    let open = std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeSet::<String>::new()));
    let open_override = std::sync::Arc::clone(&open);
    app.update(visual, |this, _| {
        this.connected_override = Some(std::sync::Arc::new(move |connection: &str| open_override.lock().unwrap().contains(connection)));
    });

    oa_click(visual, "replication-discover");
    wait_until(visual, "the closed admin seed", |visual| view.read_with(visual, |view, _| view.pending.is_some()));
    assert!(view.read_with(visual, |view, _| view.live.as_ref().is_some_and(|live| live.detection.is_none())));
    assert!(view.read_with(visual, |view, _| view.draft.is_none()), "an existing mesh never gets a draft while waiting");
    assert!(app.read_with(visual, |this, _| this.navigator.cluster(DISCOVERY_DRAFT_ID).is_none()));
    assert!(visual.debug_bounds("replication-map-node-0").is_some(), "the saved topology stays visible instead of a blank live page");

    open.lock().unwrap().insert(first_admin.clone());
    app.update(visual, |this, cx| this.replication_connection_came_up(&first_admin, cx));
    wait_until(visual, "the closed admin peer", |visual| {
        view.read_with(visual, |view, _| {
            view.pending.as_ref().is_some_and(|(_, waiting)| waiting.contains(&second_admin))
        })
    });
    assert!(visual.debug_bounds("replication-map-node-0").is_some(), "the saved page remains rendered while the peer opens");
    open.lock().unwrap().insert(second_admin.clone());
    app.update(visual, |this, cx| this.replication_connection_came_up(&second_admin, cx));

    wait_until(visual, "the closed named mesh adoption", |visual| {
        view.read_with(visual, |view, _| view.notice.as_deref().is_some_and(|notice| notice.contains("Already saved")))
    });
    assert!(normal_a.lock().unwrap().statements.is_empty(), "the normal variant is never opened or read");
    assert!(normal_b.lock().unwrap().statements.is_empty(), "the normal peer is never opened or read");
    assert!(view.read_with(visual, |view, _| view.live.is_none() && view.draft.is_none()));
    assert_eq!(view.read_with(visual, |view, _| view.selected.clone()), Some("g1".to_owned()));
    assert!(app.read_with(visual, |this, _| this.navigator.cluster(DISCOVERY_DRAFT_ID).is_none()));
    assert!(visual.debug_bounds("replication-map-node-0").is_some(), "adoption returns to the non-empty named page");
    assert_eq!(engine_storage::replication::list(&db).expect("the groups read").len(), 1);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn discovery_keeps_a_conflicting_mesh_live_instead_of_overwriting_the_named_cluster(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    let second = second_id.to_string();
    let (a, b) = discovery_health_pair();
    let (app, visual) = rig(cx, vec![a, b]);
    push_second(&app, visual, second_id);
    let dir = std::env::temp_dir().join(format!("tablex-discovery-conflict-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    save_mesh(&db, "g1", "warehouse mesh", vec![warehouse_node(OA_PG), warehouse_node(&second)]);
    record_discovery_run(&db, "g1", OA_PG, &second, "old_sub");
    open_on_store(&app, visual, &db);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    let connection = NavigatorNodeId::Connection { connection: OA_PG.into() };
    oa_menu_on(&app, visual, &connection, "connection-menu-replication");
    wait_until(visual, "the conflicting live detection", |visual| {
        view.read_with(visual, |view, _| view.live.as_ref().is_some_and(|live| live.detection.is_some()))
    });
    assert!(view.read_with(visual, |view, _| view.live.is_some()), "different pub/sub remains a new live discovery");
    assert!(visual.debug_bounds("replication-save").is_some(), "the user can still save it separately");
    assert_eq!(engine_storage::replication::list(&db).expect("the groups read").len(), 1);
    assert_eq!(engine_storage::replication::runs(&db, "g1").expect("the history reads").len(), 1, "the named history is untouched");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn the_monitor_button_saves_a_health_task_for_the_saved_group(cx: &mut TestAppContext) {
    // A page with a discovered mesh, built as the discovery test builds it: the
    // Postgres fixture and a second fixture connection, each subscribing to the other.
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
    open_on_store(&app, visual, &group_db);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    app.update(visual, |this, _| this.tasks.db = Some(tasks_db.clone()));
    settle(visual);
    // The menu seeds the live discovery; the scan finds the mesh on its own.
    let connection = NavigatorNodeId::Connection { connection: OA_PG.into() };
    oa_menu_on(&app, visual, &connection, "connection-menu-replication");
    wait_until(visual, "the discovery to finish", |visual| {
        view.read_with(visual, |view, _| view.live.as_ref().is_some_and(|live| live.detection.is_some()))
    });
    settle(visual);
    // Name the mesh and save it; the saved cluster's sidebar menu owns Monitor now.
    type_group_name(visual, "warehouse mesh");
    assert_eq!(
        app.read_with(visual, |this, _| this.navigator.cluster(DISCOVERY_DRAFT_ID).map(|cluster| cluster.name.clone())),
        Some("warehouse mesh".into()),
        "the input names the temporary sidebar row"
    );
    oa_click(visual, "replication-save");
    settle(visual);
    assert!(view.read_with(visual, |view, _| view.selected.is_some()), "the group saved and selected");
    let groups = engine_storage::replication::list(&group_db).expect("the temp store reads");
    assert_eq!(groups.len(), 1);
    let cluster = NavigatorNodeId::cluster(&groups[0].id);
    assert!(app.read_with(visual, |this, _| this.navigator.visible_index(&cluster)).is_some(), "the save projected a sidebar cluster");
    oa_menu_on(&app, visual, &cluster, "cluster-menu-monitor");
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

// ---- The central topology and its sidebar clusters ---------------------------------------

/// A healthy mesh node for discovery: every privilege read answers, no gaps.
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

/// A healthy node for the sidebar cluster's Check now action.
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
        (checks::PUBLICATIONS_SQL, vec![]),
        (checks::TABLES_SQL, vec![]),
    ])
}

/// One discovery seed with no links, for the transient map's responsive layout.
fn quiet_discovery_node() -> NodeState {
    scripted(vec![
        ("pg_publication", vec![]),
        ("subname FROM pg_subscription", vec![]),
        ("current_database()", vec![row(&["warehouse", "db_owner", "PostgreSQL 16.4", "10.0.0.1", "5432"])]),
        ("pg_control_system()", vec![row(&["111"])]),
        ("subslotname FROM", vec![]),
        ("subconninfo", vec![]),
        ("pg_stat_replication", vec![]),
        ("pg_stat_wal_receiver", vec![]),
    ])
}

#[gpui::test]
fn the_central_page_maps_the_selected_cluster_and_checks_it_from_the_sidebar(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("tablex-map-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    let second_id = uuid::Uuid::new_v4();
    save_mesh(&db, "g1", "warehouse mesh", vec![warehouse_node(OA_PG), warehouse_node(&second_id.to_string())]);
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
    ] {
        assert!(visual.debug_bounds(selector).is_none(), "the saved page removed {selector}");
    }
    let cluster = NavigatorNodeId::cluster("g1");
    assert!(menu_has(&app, visual, &cluster, "cluster-menu-check"));
    assert!(menu_has(&app, visual, &cluster, "cluster-menu-monitor"));
    assert!(menu_has(&app, visual, &cluster, "cluster-menu-rename"));
    // Check now is a sidebar cluster action and records the same health run as before.
    oa_menu_on(&app, visual, &cluster, "cluster-menu-check");
    wait_until(visual, "the check to finish", |visual| view.read_with(visual, |view, _| view.busy.is_none()));
    settle(visual);
    let runs = engine_storage::replication::runs(&db, "g1").expect("the history reads");
    assert_eq!(runs.len(), 2, "{runs:?}");
    assert_eq!(runs[0].outcome, "ok", "the newest run first: {runs:?}");
    assert_eq!(runs[0].started_by, "manual");
    assert!(runs[0].result_json.contains(OA_PG), "{}", runs[0].result_json);
    assert!(visual.debug_bounds("replication-map-node-0").is_some());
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
fn the_discovery_draft_uses_the_slim_cluster_page(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("tablex-draft-page-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    let (app, visual) = rig(cx, vec![quiet_discovery_node()]);
    open_on_store(&app, visual, &db);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    let connection = NavigatorNodeId::Connection { connection: OA_PG.into() };
    oa_menu_on(&app, visual, &connection, "connection-menu-replication");
    wait_until(visual, "the draft map to render", |visual| visual.debug_bounds("replication-map-node-0").is_some());
    assert!(view.read_with(visual, |view, _| view.live.is_some() && view.draft.is_some()));
    let draft = NavigatorNodeId::cluster(DISCOVERY_DRAFT_ID);
    assert!(app.read_with(visual, |this, _| this.navigator.visible_index(&draft)).is_some());
    for selector in ["replication-live-dismiss", "replication-group-name", "replication-save"] {
        assert!(visual.debug_bounds(selector).is_some(), "the draft retains {selector}");
    }
    for selector in [
        "replication-box-tab-log",
        "replication-box-tab-listing",
        "replication-problems-empty",
        "replication-map-diagram-col",
        "replication-map-table-col",
        "replication-live-footer",
    ] {
        assert!(visual.debug_bounds(selector).is_none(), "the old middle page removed {selector}");
    }
    for size in [(1280.0, 1200.0), (700.0, 600.0), (1000.0, 1300.0)] {
        visual.simulate_resize(gpui::size(gpui::px(size.0), gpui::px(size.1)));
        settle(visual);
        let title = visual.debug_bounds("replication-groups-title-bar").expect("the slim draft bar");
        assert!(f32::from(title.size.height) < 64.0, "the draft bar stays slim at {size:?}: {title:?}");
        assert!(visual.debug_bounds("replication-map-node-0").is_some());
    }
    let ordinary = NavigatorNodeId::Connection { connection: OA_PG.into() };
    app.update(visual, |this, _| {
        assert!(this.navigator.select_visible(&ordinary, false, false));
    });
    click_row(&app, visual, &draft);
    assert_eq!(view.read_with(visual, |view, _| view.selected.clone()), Some(DISCOVERY_DRAFT_ID.to_owned()));
    assert!(view.read_with(visual, |view, _| view.busy.is_none() && view.pending.is_none()), "opening a draft starts no saved health run");
    assert!(menu_has(&app, visual, &draft, "cluster-menu-dismiss"));
    assert!(!menu_has(&app, visual, &draft, "cluster-menu-check"), "a draft has no saved-cluster check action");
    oa_click(visual, "replication-live-dismiss");
    settle(visual);
    assert!(view.read_with(visual, |view, _| view.live.is_none() && view.draft.is_none()));
    assert!(app.read_with(visual, |this, _| this.navigator.cluster(DISCOVERY_DRAFT_ID).is_none()), "dismiss removes the temporary row");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[gpui::test]
fn the_central_discover_button_reseeds_after_its_view_handler_ends(cx: &mut TestAppContext) {
    let dir = std::env::temp_dir().join(format!("tablex-central-discover-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    let node = quiet_discovery_node();
    let (app, visual) = rig(cx, vec![node.clone(), node.clone()]);
    open_on_store(&app, visual, &db);
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    // Two clicks cover the initial seed and re-seeding the already-open view. Before
    // the defer fix, the first click panicked trying to update GroupsView twice.
    for _ in 0..2 {
        let reads_before = node.lock().unwrap().statements.len();
        oa_click(visual, "replication-discover");
        wait_until(visual, "the central Discover button to finish discovery", |visual| {
            let reads = node.lock().unwrap().statements.len();
            reads > reads_before
                && view.read_with(visual, |view, _| view.live.as_ref().is_some_and(|live| live.detection.is_some()))
        });
        assert!(view.read_with(visual, |view, _| view.live.as_ref().is_some_and(|live| live.seed == OA_PG)));
    }
    assert_eq!(
        app.read_with(visual, |this, _| this.workspace.tabs().iter().filter(|tab| tab.kind == TabKind::ReplicationGroups).count()),
        1,
        "re-seeding reuses the singleton tab"
    );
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
fn the_cluster_toolbar_menu_offers_creation_and_discovery_without_a_tree_root(cx: &mut TestAppContext) {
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
    assert!(visual.debug_bounds("cluster-toolbar-discover").is_some());
    visual.simulate_keystrokes("escape");
    settle(visual);

    app.update(visual, |this, _| {
        this.navigator
            .set_search(crate::navigator::SearchOptions { query: "warehouse".into(), ..Default::default() })
            .expect("the search parses");
    });
    settle(visual);
    assert!(app.read_with(visual, |this, _| this.navigator.visible_index(&cluster)).is_none(), "catalog search hides cluster rows");
    assert!(visual.debug_bounds("sidebar-clusters").is_some(), "search does not remove the toolbar action");
    app.update(visual, |this, _| this.navigator.set_search(Default::default()).expect("the empty search parses"));
    settle(visual);
    assert!(app.read_with(visual, |this, _| this.navigator.visible_index(&cluster)).is_some());

    click_debug_button(visual, "sidebar-clusters");
    click_debug_button(visual, "cluster-toolbar-discover");
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    wait_until(visual, "the toolbar Discover action to seed live discovery", |visual| {
        view.read_with(visual, |view, _| view.live.as_ref().is_some_and(|live| live.detection.is_some()))
    });
    assert!(view.read_with(visual, |view, _| view.live.as_ref().is_some_and(|live| live.seed == OA_PG)));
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
    assert_eq!(created.body.conflict_policy, ConflictPolicy::Unspecified);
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
        ("pg_stat_user_tables", vec![]),
        ("subslotname FROM", vec![]),
        ("subconninfo", vec![]),
        ("pg_stat_replication", vec![]),
        ("pg_stat_wal_receiver", vec![]),
        ("server_version_num", vec![row(&["160004"])]),
        ("pg_roles", vec![row(&["db_owner", "t", "f", "f", "f", "t", "t", "f", "-1", "infinity"])]),
        ("pg_has_role", vec![row(&["t"])]),
        ("has_database_privilege", vec![row(&["warehouse", "t"])]),
        ("SHOW wal_level", vec![row(&["logical"])]),
        ("has_table_privilege", vec![]),
        ("pg_get_userbyid", vec![]),
    ])
}

/// Two nodes that answer both discovery and health reads as a bidirectional mesh.
fn discovery_health_pair() -> (NodeState, NodeState) {
    let a = auto_open_node("10.0.0.1", "5432", "111");
    set_answer(&a, "subslotname FROM", vec![row(&["a_from_b", "t", "none", "a_slot"])]);
    set_answer(&a, "subconninfo", vec![row(&["a_from_b", "host=127.0.0.1 port=5433 dbname=warehouse user=db_owner"])]);
    set_answer(&a, "subdisableonerr", vec![row(&["a_from_b", "t", "none", "a_slot", "f", "cx_pub"])]);
    set_answer(&a, "pg_publication", vec![row(&["cx_pub", "t", "0"])]);
    set_answer(&a, "pg_stat_user_tables", vec![]);
    let b = auto_open_node("10.0.0.2", "5433", "222");
    set_answer(&b, "subslotname FROM", vec![row(&["b_from_a", "t", "none", "b_slot"])]);
    set_answer(&b, "subconninfo", vec![row(&["b_from_a", "host=fixture.invalid port=5432 dbname=warehouse user=db_owner"])]);
    set_answer(&b, "subdisableonerr", vec![row(&["b_from_a", "t", "none", "b_slot", "f", "cx_pub"])]);
    set_answer(&b, "pg_publication", vec![row(&["cx_pub", "t", "0"])]);
    set_answer(&b, "pg_stat_user_tables", vec![]);
    (a, b)
}

/// The same mesh, but its subscription conninfos name the admin credential.
fn discovery_admin_pair() -> (NodeState, NodeState) {
    let (a, b) = discovery_health_pair();
    set_answer(&a, "subconninfo", vec![row(&["a_from_b", "host=127.0.0.1 port=5433 dbname=warehouse user=postgres"])]);
    set_answer(&b, "subconninfo", vec![row(&["b_from_a", "host=fixture.invalid port=5432 dbname=warehouse user=postgres"])]);
    (a, b)
}

/// Records the object names a completed discovery of `discovery_health_pair` finds.
fn record_discovery_run(db: &std::path::Path, group: &str, first: &str, second: &str, first_subscription: &str) {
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
    .expect("the discovery history records");
}

/// A node whose subscription names an upstream, for the candidate search: the
/// conninfo the scan matches against the saved connections' URIs.
fn with_upstream(node: NodeState, sub: &str, conninfo: &str) -> NodeState {
    {
        let mut state = node.lock().unwrap();
        for (needle, answer) in state.answers.iter_mut() {
            if *needle == "subslotname FROM" {
                *answer = Ok(vec![row(&[sub, "t", "none", "slot_sub"])]);
            }
            if *needle == "subconninfo" {
                *answer = Ok(vec![row(&[sub, conninfo])]);
            }
        }
    }
    node
}

/// A node whose sender row names a subscription slot and a subscriber address.
fn with_sender(node: NodeState, slot: &str, application: &str, client_addr: &str) -> NodeState {
    {
        let mut state = node.lock().unwrap();
        for (needle, answer) in state.answers.iter_mut() {
            if *needle == "pg_stat_replication" {
                *answer = Ok(vec![row(&[slot, application, client_addr, "5432", "streaming"])]);
            }
        }
    }
    node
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

/// Another credential for the first fixture server, used to prove variant matching.
fn push_first_variant(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: uuid::Uuid) {
    app.update(visual, |this, cx| {
        this.saved_connections.push(SavedConnection {
            id,
            name: "pg1 admin".into(),
            uri: "postgres://postgres@fixture.invalid/warehouse".into(),
            kind: ConnectionKind::Postgres,
            save_password: false,
            is_pinned: false,
            disabled: false,
            ssh_tunnel: false,
            preset: tested_preset(),
        });
        this.navigator.set_connections(this.saved_connections.clone());
        cx.notify();
    });
    settle(visual);
}


/// The admin credential for the second fixture server.
fn push_second_variant(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: uuid::Uuid) {
    app.update(visual, |this, cx| {
        this.saved_connections.push(SavedConnection {
            id,
            name: "pg2 admin".into(),
            uri: "postgres://postgres@127.0.0.1:5433/warehouse".into(),
            kind: ConnectionKind::Postgres,
            save_password: false,
            is_pinned: false,
            disabled: false,
            ssh_tunnel: false,
            preset: tested_preset(),
        });
        this.navigator.set_connections(this.saved_connections.clone());
        cx.notify();
    });
    settle(visual);
}

#[gpui::test]
fn a_closed_seed_connection_opens_for_the_live_discovery(cx: &mut TestAppContext) {
    let (app, visual) = rig(cx, vec![auto_open_node("10.0.0.1", "5432", "111"), auto_open_node("10.0.0.1", "5432", "111")]);
    // Every connection reads as closed: the menu still offers Replication, and the
    // page opens instead of refusing — the seeded scan waits for the connection.
    set_connected(&app, visual, false);
    let connection = NavigatorNodeId::Connection { connection: OA_PG.into() };
    oa_menu_on(&app, visual, &connection, "connection-menu-replication");
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    wait_until(visual, "the page waits for the connection", |visual| view.read_with(visual, |view, _| view.pending.is_some()));
    assert!(
        view.read_with(visual, |view, _| view.live.as_ref().is_some_and(|live| live.detection.is_none())),
        "nothing read while closed"
    );
    let notice = view.read_with(visual, |view, _| view.notice.clone());
    assert!(notice.as_deref().is_some_and(|text| text.contains("Opening")), "{notice:?}");
    // The connection answers: the root's fan-out runs the deferred scan.
    set_connected(&app, visual, true);
    app.update(visual, |this, cx| this.replication_connection_came_up(OA_PG, cx));
    settle(visual);
    wait_until(visual, "the deferred scan", |visual| {
        view.read_with(visual, |view, _| view.live.as_ref().is_some_and(|live| live.detection.is_some()))
    });
    assert!(view.read_with(visual, |view, _| view.pending.is_none()), "nothing waits any more");
}

#[gpui::test]
fn a_discovery_waits_for_its_candidate_connections(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    // The seed's subscription names the second connection in its conninfo, so the
    // candidate search reads it — and waits while it is closed.
    let seed = with_upstream(
        auto_open_node("10.0.0.1", "5432", "111"),
        "sub_b",
        "host=127.0.0.1 port=5433 dbname=warehouse user=db_owner",
    );
    let (app, visual) = rig(cx, vec![seed, auto_open_node("10.0.0.2", "5433", "222"), auto_open_node("10.0.0.2", "5433", "222")]);
    push_second(&app, visual, second_id);
    // The seed reads as open, the candidate as closed.
    app.update(visual, |this, _| {
        this.connected_override = Some(std::sync::Arc::new(move |connection: &str| connection == OA_PG));
    });
    let connection = NavigatorNodeId::Connection { connection: OA_PG.into() };
    oa_menu_on(&app, visual, &connection, "connection-menu-replication");
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    wait_until(visual, "the scan waits for the candidate", |visual| view.read_with(visual, |view, _| view.pending.is_some()));
    assert!(
        view.read_with(visual, |view, _| view.live.as_ref().is_some_and(|live| live.detection.is_none())),
        "nothing matched while closed"
    );
    // The candidate answers: the scan reads it and matches over both snapshots.
    app.update(visual, |this, _| {
        this.connected_override = Some(std::sync::Arc::new(move |_| true));
    });
    app.update(visual, |this, cx| this.replication_connection_came_up(&second_id.to_string(), cx));
    settle(visual);
    wait_until(visual, "the deferred scan", |visual| {
        view.read_with(visual, |view, _| view.live.as_ref().is_some_and(|live| live.detection.is_some()))
    });
    let detection = view.read_with(visual, |view, _| view.live.as_ref().and_then(|live| live.detection.clone()).expect("a run"));
    assert_eq!(detection.edges.len(), 1, "{detection:?}");
    assert!(view.read_with(visual, |view, _| view.pending.is_none()), "nothing waits any more");
}

#[gpui::test]
fn a_discovery_falls_back_to_same_database_connections_behind_port_mappings(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    // The conninfo names the Docker service pg1:5432, while the saved connection is
    // localhost:5433. No direct URI match is possible, so the same-database fallback
    // reads the second connection and its sender slot confirms the link.
    let seed = with_upstream(
        auto_open_node("10.89.1.2", "5432", "222"),
        "sub_pg2_from_pg1",
        "host=pg1 port=5432 dbname=warehouse user=db_owner",
    );
    let second = with_sender(
        auto_open_node("10.89.1.3", "5432", "111"),
        "slot_sub",
        "sub_pg2_from_pg1",
        "10.89.1.2/32",
    );
    let (app, visual) = rig(cx, vec![seed, second]);
    push_second(&app, visual, second_id);
    let connection = NavigatorNodeId::Connection { connection: OA_PG.into() };
    oa_menu_on(&app, visual, &connection, "connection-menu-replication");
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    wait_until(visual, "the fallback discovery", |visual| {
        view.read_with(visual, |view, _| view.live.as_ref().is_some_and(|live| live.detection.is_some()))
    });
    let (candidates, detection) = view.read_with(visual, |view, _| {
        let live = view.live.as_ref().expect("the live view");
        (live.candidates.clone(), live.detection.clone().expect("the detection"))
    });
    assert_eq!(candidates, vec![second_id.to_string()], "the fallback selected the saved peer");
    assert_eq!(detection.nodes.len(), 2, "{:?}", detection.nodes);
    assert_eq!(detection.edges.len(), 1, "{:?}", detection.edges);
    assert_eq!(detection.edges[0].publisher.connection_id, second_id.to_string());
    assert!(detection.unknown.is_empty(), "the /32 sender address folds into the known seed: {:?}", detection.unknown);
    assert!(detection.pending.is_empty(), "{:?}", detection.pending);
}

#[gpui::test]
fn a_failed_open_tells_the_waiting_discovery_why(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    let seed = with_upstream(
        auto_open_node("10.0.0.1", "5432", "111"),
        "sub_b",
        "host=127.0.0.1 port=5433 dbname=warehouse user=db_owner",
    );
    let (app, visual) = rig(cx, vec![seed, auto_open_node("10.0.0.2", "5433", "222")]);
    push_second(&app, visual, second_id);
    app.update(visual, |this, _| {
        this.connected_override = Some(std::sync::Arc::new(move |connection: &str| connection == OA_PG));
    });
    let connection = NavigatorNodeId::Connection { connection: OA_PG.into() };
    oa_menu_on(&app, visual, &connection, "connection-menu-replication");
    let view = app.read_with(visual, |this, _| this.replication_groups.view.clone().expect("the central page opened"));
    wait_until(visual, "the scan waits for the candidate", |visual| view.read_with(visual, |view, _| view.pending.is_some()));
    // The connect fails terminally: the waiting scan stops and says why.
    app.update(visual, |this, cx| this.replication_connect_failed(&second_id.to_string(), "the server refused the password", cx));
    settle(visual);
    assert!(view.read_with(visual, |view, _| view.pending.is_none()), "it stops waiting");
    assert!(
        view.read_with(visual, |view, _| view.live.as_ref().is_some_and(|live| live.detection.is_none())),
        "nothing ran"
    );
    let notice = view.read_with(visual, |view, _| view.notice.clone());
    assert!(notice.as_deref().is_some_and(|text| text.contains("refused the password")), "{notice:?}");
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
fn a_cluster_is_deleted_from_its_sidebar_menu_after_confirmation(cx: &mut TestAppContext) {
    let second_id = uuid::Uuid::new_v4();
    let (app, visual) = rig(cx, vec![mesh_node()]);
    push_second(&app, visual, second_id);
    let dir = std::env::temp_dir().join(format!("tablex-group-delete-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    save_mesh(&db, "g1", "warehouse mesh", vec![warehouse_node(OA_PG), warehouse_node(&second_id.to_string())]);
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
    assert!(app.read_with(visual, |this, _| this.navigator.cluster("g1").is_some()));
    // Confirming deletes the record and clears the central selection and sidebar row.
    oa_menu_on(&app, visual, &cluster, "cluster-menu-delete");
    visual.simulate_keystrokes("enter");
    settle(visual);
    assert!(engine_storage::replication::list(&db).expect("the store reads").is_empty(), "the cluster is deleted");
    assert!(view.read_with(visual, |view, _| view.rows.is_empty()), "the central rows are empty");
    assert!(view.read_with(visual, |view, _| view.selected.is_none()), "the selection is cleared");
    assert!(app.read_with(visual, |this, _| this.navigator.cluster("g1").is_none()), "the sidebar projection is cleared");
    assert!(app.read_with(visual, |this, _| this.navigator.visible_index(&cluster)).is_none());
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
    set_answer(&publisher, "pg_publication", vec![row(&["cx_pub", "t", "0"])]);
    let subscriber = auto_open_node("10.0.0.2", "5432", "222");
    // Discovery and health are separate reads with different selected columns.
    set_answer(&subscriber, "subslotname FROM", vec![row(&["sub_a", "t", "none", "slot_a"])]);
    set_answer(&subscriber, "subdisableonerr", vec![row(&["sub_a", "t", "none", "slot_a", "f", "cx_pub"])]);
    set_answer(
        &subscriber,
        "subconninfo",
        vec![row(&["sub_a", "host=10.0.0.1 port=5432 dbname=warehouse user=db_owner"])],
    );
    set_answer(&subscriber, "latest_end_lsn", vec![row(&["sub_a", "42", "0/1", "0/1"])]);
    // Check now reads health first; the following sidebar flow reads discovery second.
    let (app, visual) = rig(cx, vec![publisher.clone(), subscriber.clone(), publisher, subscriber]);
    push_second(&app, visual, second_id);
    let dir = std::env::temp_dir().join(format!("tablex-open-refresh-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("app.db");
    save_mesh(&db, "g1", "warehouse mesh", vec![warehouse_node(OA_PG), warehouse_node(&second)]);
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
    set_answer(&node, "pg_publication", vec![row(&["cx_pub", "t", "0"])]);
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

    set_answer(&node, "pg_publication", vec![row(&["cx_pub_next", "t", "0"])]);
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
