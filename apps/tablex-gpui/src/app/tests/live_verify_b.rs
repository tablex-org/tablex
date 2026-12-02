// Live verification of the 0.1.15 work against real servers (all `#[ignore]`d: they need a server of their own).
//
//   TABLEX_TEST_MONGO_URI=mongodb://HOST:PORT                         a `mongod` of its own (nothing of the user's)
//   TABLEX_TEST_POSTGIS_URI=postgres://tablex:tablex@HOST:PORT/tablex  a PostgreSQL with the `postgis` extension installed
//
// Each test creates scratch objects under a random name and drops them again (also when it fails).

// ---- MongoDB: the Indexes folder with names that hold ':' ------------------------------------------------------------

/// Drops the scratch MongoDB databases of a test, on success and on a panic alike.
struct VbMongoCleanup(std::sync::Arc<engine_driver_host::SharedDriverSession>, Vec<String>);

impl Drop for VbMongoCleanup {
    fn drop(&mut self) {
        for database in &self.1 {
            let _ = vb_mongo_mutate(&self.0, database, crate::mongo_admin::MongoAdminOp::DropDatabase, None);
        }
    }
}

fn vb_mongo_mutate(
    session: &std::sync::Arc<engine_driver_host::SharedDriverSession>,
    database: &str,
    op: crate::mongo_admin::MongoAdminOp,
    partial_filter: Option<serde_json::Value>,
) -> Result<(), String> {
    let operation = session.begin_operation().map_err(|error| error.to_string())?;
    let mut request = op.mutation(database, operation.id());
    if let Some(filter) = partial_filter {
        request.payload["options"]["partialFilterExpression"] = filter;
    }
    session.mutate(&operation, request).map(|_| ()).map_err(|error| error.to_string())
}

fn vb_expand_id(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &NavigatorNodeId) {
    app.update(visual, |this, cx| {
        let row = this.navigator.visible_rows().into_iter().find(|row| &row.id == id).unwrap_or_else(|| panic!("{id:?} is a visible row"));
        this.handle_navigator_disclosure(&row, cx);
    });
    settle(visual);
}

/// What the server itself lists for one collection's indexes (the same call the folder makes).
fn vb_server_indexes(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, key: &str, database: &str, collection: &str) -> Vec<crate::mongo_admin::MongoIndexInfo> {
    type Listed = Option<Result<Vec<crate::mongo_admin::MongoIndexInfo>, String>>;
    let sink: std::sync::Arc<std::sync::Mutex<Listed>> = Default::default();
    let out = sink.clone();
    app.update(visual, |this, cx| {
        this.list_mongo_indexes(key, database, collection, Box::new(move |_, result, _| *out.lock().unwrap() = Some(result)), cx);
    });
    wait_until(visual, "the server's index list", |_| sink.lock().unwrap().is_some());
    let result = sink.lock().unwrap().take().unwrap();
    result.unwrap_or_else(|error| panic!("listing {database}.{collection}: {error}"))
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MONGO_URI (a mongod of its own)"]
fn live_verify_b_mongodb_indexes_with_colons_partial_ttl_and_drop(cx: &mut TestAppContext) {
    use crate::mongo_admin::{IndexKeyType, MongoAdminOp, NewIndex};
    let Ok(uri) = std::env::var("TABLEX_TEST_MONGO_URI") else {
        eprintln!("skipped: set TABLEX_TEST_MONGO_URI to a mongod of its own");
        return;
    };
    let unique_part = uuid::Uuid::new_v4().to_simple().to_string()[..8].to_owned();
    // Database `p`, and database `p:a`: collection `a:b` of the first and `b` of the second have ids made of the same
    // characters once glued with ':' (`p:a:b`), as do the index rows.
    let p = format!("tx_vb_{unique_part}");
    let q = format!("{p}:a");
    let rig = nav_rig(cx, ConnectionKind::Mongodb, ("dbengine-mongo", "abi-v2"), &uri);
    let (app, key, session) = (rig.app.clone(), rig.key.clone(), rig.session.clone());
    let visual = rig.visual;
    let _cleanup = VbMongoCleanup(session.clone(), vec![p.clone(), q.clone()]);

    let ascending = |field: &str| vec![(field.to_owned(), IndexKeyType::Ascending)];
    let form = |keys: Vec<(String, IndexKeyType)>, name: &str, unique: bool, ttl: &str| NewIndex::from_form(&keys, name, unique, false, ttl).unwrap();
    let make = |database: &str, collection: &str, index: NewIndex, partial: Option<serde_json::Value>| {
        vb_mongo_mutate(&session, database, MongoAdminOp::CreateIndex { collection: collection.into(), index }, partial).unwrap_or_else(|error| panic!("{database}.{collection}: {error}"));
    };
    // The driver refuses to create a database whose name holds ':' (`validate_database_name`), but a server has them (made by
    // another tool): `q` appears with its first index.
    vb_mongo_mutate(&session, &p, MongoAdminOp::CreateDatabase, None).unwrap();
    assert!(vb_mongo_mutate(&session, &q, MongoAdminOp::CreateDatabase, None).is_err(), "Create Database refuses a name with ':'");
    make(&p, "a:b", form(ascending("f"), "x:1", true, ""), None);
    make(
        &p,
        "a:b",
        form(vec![("t".into(), IndexKeyType::Descending)], "ttl:partial", false, "3600"),
        Some(serde_json::json!({"status": "active", "qty": {"$gt": 5}})),
    );
    make(&p, "a:b", form(vec![("c".into(), IndexKeyType::Ascending), ("d".into(), IndexKeyType::Descending)], "", false, ""), None);
    make(&p, "a", form(ascending("g"), "x:1", false, ""), None);
    make(&p, "a", form(ascending("h"), "b:x:1", false, ""), None);
    make(&q, "b", form(ascending("i"), "x:1", true, ""), None);

    // The tree: connection, the three databases, collections, Indexes folders.
    app.update(visual, |this, cx| {
        this.navigator.enable_provider(&key);
        let request = this.navigator.toggle_expansion(&NavigatorNodeId::Connection { connection: key.clone() }).request.expect("the databases load");
        this.dispatch_provider_load(request, cx);
    });
    let waiting = app.clone();
    let names = (p.clone(), q.clone());
    wait_until(visual, "the scratch databases", |visual| {
        let labels = sidebar_labels(&waiting, visual);
        labels.contains(&names.0) && labels.contains(&names.1)
    });
    expand_sidebar_row(&app, visual, &p);
    let waiting = app.clone();
    wait_until(visual, "the collections of the first database", |visual| {
        let labels = sidebar_labels(&waiting, visual);
        labels.iter().any(|l| l == "a") && labels.iter().any(|l| l == "a:b")
    });
    expand_sidebar_row(&app, visual, &q);
    let waiting = app.clone();
    wait_until(visual, "the collection of the second database", |visual| sidebar_labels(&waiting, visual).iter().any(|l| l == "b"));
    for collection in ["a:b", "a", "b"] {
        expand_sidebar_row(&app, visual, collection);
    }
    let folder = |database: &str, collection: &str| NavigatorNodeId::Provider { connection: key.clone(), node: super::mongo_index_tree::folder_id(database, collection) };
    let item = |database: &str, collection: &str, name: &str| NavigatorNodeId::Provider { connection: key.clone(), node: super::mongo_index_tree::item_id(database, collection, name) };
    let targets = [(p.as_str(), "a:b", 4usize), (p.as_str(), "a", 3), (q.as_str(), "b", 2)];
    for (database, collection, count) in targets {
        let id = folder(database, collection);
        let waiting = (app.clone(), id.clone());
        wait_until(visual, "an Indexes folder row", |visual| waiting.0.read_with(visual, |this, _| this.navigator.visible_index(&waiting.1).is_some()));
        vb_expand_id(&app, visual, &id);
        let waiting = (app.clone(), id.clone());
        wait_until(visual, "the indexes of a folder", |visual| {
            waiting.0.read_with(visual, |this, _| this.navigator.loaded_children(&waiting.1).is_some_and(|children| children.len() == count))
        });
    }
    settle(visual);

    // Each folder holds exactly its own rows, under ids that no other folder's rows can share.
    let expected: [(&str, &str, Vec<&str>); 3] = [
        (&p, "a:b", vec!["_id_", "x:1", "ttl:partial", "c_1_d_-1"]),
        (&p, "a", vec!["_id_", "x:1", "b:x:1"]),
        (&q, "b", vec!["_id_", "x:1"]),
    ];
    let mut all_ids = std::collections::BTreeSet::new();
    for (database, collection, names) in &expected {
        let children = app.read_with(visual, |this, _| this.navigator.loaded_children(&folder(database, collection)).unwrap().to_vec());
        let want: Vec<NavigatorNodeId> = names.iter().map(|name| item(database, collection, name)).collect();
        assert_eq!(children, want, "{database}.{collection}");
        for id in children {
            assert!(all_ids.insert(format!("{id:?}")), "an index row id appears twice: {id:?}");
        }
    }
    assert_eq!(all_ids.len(), 9);

    // The rows' text comes from the numbers the driver reports as extended JSON.
    let details = app.read_with(visual, |this, _| {
        let node = |id: &NavigatorNodeId| this.navigator.provider_node(id).unwrap().clone();
        [node(&item(&p, "a:b", "x:1")), node(&item(&p, "a:b", "ttl:partial")), node(&item(&p, "a:b", "c_1_d_-1"))].map(|n| n.subtitle.unwrap_or_default())
    });
    eprintln!("row details {details:?}");
    assert_eq!(details[0], "f:1 \u{00B7} unique");
    assert!(details[1].starts_with("t:-1 \u{00B7} TTL 3600 s"), "{:?}", details[1]);
    assert_eq!(details[2], "c:1, d:-1");
    assert!(details[1].matches('\u{00B7}').count() == 2, "TTL and partial are both shown: {:?}", details[1]);

    // Copy Definition: JSON the server takes back, with the partial filter and the TTL.
    let copy = |app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &NavigatorNodeId| -> String {
        visual.update(|_, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(String::new())));
        oa_menu_on(app, visual, id, "mongo-index-menu-copy-definition");
        visual.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text())).expect("a definition")
    };
    let text = copy(&app, visual, &item(&p, "a:b", "ttl:partial"));
    eprintln!("ttl:partial definition: {text}");
    let json: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
    assert_eq!(json["name"], "ttl:partial");
    assert_eq!(json["key"]["t"].as_i64(), Some(-1));
    assert_eq!(json["expireAfterSeconds"].as_i64(), Some(3600));
    assert!(json["partialFilterExpression"].is_object(), "{text}");
    assert_eq!(json["partialFilterExpression"]["status"], "active", "{text}");
    assert!(json["partialFilterExpression"]["qty"]["$gt"].is_object() || json["partialFilterExpression"]["qty"]["$gt"].is_number(), "{text}");
    let text = copy(&app, visual, &item(&p, "a:b", "x:1"));
    let json: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
    assert_eq!((json["name"].as_str(), json["unique"].as_bool(), json["key"]["f"].as_i64()), (Some("x:1"), Some(true), Some(1)), "{text}");
    let text = copy(&app, visual, &item(&p, "a:b", "c_1_d_-1"));
    let json: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
    let key_order: Vec<&String> = json["key"].as_object().unwrap().keys().collect();
    assert_eq!(key_order, ["c", "d"], "{text}");
    assert_eq!(json["key"]["d"].as_i64(), Some(-1), "{text}");
    // The Copy Definition of an index of the second database is that index's, not a namesake's.
    let text = copy(&app, visual, &item(&q, "b", "x:1"));
    let json: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
    assert_eq!(json["key"]["i"].as_i64(), Some(1), "{text}");
    let text = copy(&app, visual, &item(&p, "a", "x:1"));
    let json: serde_json::Value = serde_json::from_str(&text).expect("valid JSON");
    assert_eq!((json["key"]["g"].as_i64(), json["unique"].as_bool()), (Some(1), None), "{text}");

    // `_id_` cannot be dropped, in any of the folders.
    for (database, collection) in [(&p, "a:b"), (&p, "a"), (&q, "b")] {
        assert_eq!(
            b3_menu_entries(&app, visual, &item(database, collection, "_id_"), &B3_INDEX_MENU),
            ["sidebar-menu-copy-name", "mongo-index-menu-copy-definition"],
            "{database}.{collection}"
        );
    }

    // Drop Index of `x:1` of `a:b` of the first database: only that one goes.
    oa_menu_on(&app, visual, &item(&p, "a:b", "x:1"), "mongo-index-menu-drop");
    assert!(visual.debug_bounds("mongo-index-drop-command").is_some(), "the command is shown first");
    visual.simulate_keystrokes("enter");
    let waiting = (app.clone(), folder(&p, "a:b"));
    wait_until(visual, "the folder to list what is left", |visual| {
        waiting.0.read_with(visual, |this, _| this.navigator.loaded_children(&waiting.1).is_some_and(|children| children.len() == 3))
    });
    settle(visual);
    let left = app.read_with(visual, |this, _| this.navigator.loaded_children(&folder(&p, "a:b")).unwrap().to_vec());
    assert_eq!(left, [item(&p, "a:b", "_id_"), item(&p, "a:b", "ttl:partial"), item(&p, "a:b", "c_1_d_-1")]);
    // On the server, the namesakes are all still there.
    let names_of = |infos: Vec<crate::mongo_admin::MongoIndexInfo>| infos.into_iter().map(|info| info.name).collect::<Vec<_>>();
    assert_eq!(names_of(vb_server_indexes(&app, visual, &key, &p, "a:b")), ["_id_", "ttl:partial", "c_1_d_-1"]);
    assert_eq!(names_of(vb_server_indexes(&app, visual, &key, &p, "a")), ["_id_", "x:1", "b:x:1"]);
    assert_eq!(names_of(vb_server_indexes(&app, visual, &key, &q, "b")), ["_id_", "x:1"]);
    // The other folders were not touched by the refresh either.
    for (database, collection, count) in [(&p, "a", 3usize), (&q, "b", 2)] {
        let children = app.read_with(visual, |this, _| this.navigator.loaded_children(&folder(database, collection)).map(<[_]>::len));
        assert_eq!(children, Some(count), "{database}.{collection}");
    }
    // The server's own numbers (extended JSON) parse: TTL, key directions, the partial filter.
    let infos = vb_server_indexes(&app, visual, &key, &p, "a:b");
    let ttl = infos.iter().find(|info| info.name == "ttl:partial").unwrap();
    assert_eq!((ttl.ttl_seconds, ttl.keys.clone()), (Some(3600), vec![("t".to_owned(), "-1".to_owned())]));
    assert!(ttl.partial_filter.is_some());
    // Drop the second database's `x:1` the same way: the first database's `a` keeps its own.
    oa_menu_on(&app, visual, &item(&q, "b", "x:1"), "mongo-index-menu-drop");
    visual.simulate_keystrokes("enter");
    let waiting = (app.clone(), folder(&q, "b"));
    wait_until(visual, "the second folder to list what is left", |visual| {
        waiting.0.read_with(visual, |this, _| this.navigator.loaded_children(&waiting.1).is_some_and(|children| children.len() == 1))
    });
    assert_eq!(names_of(vb_server_indexes(&app, visual, &key, &q, "b")), ["_id_"]);
    assert_eq!(names_of(vb_server_indexes(&app, visual, &key, &p, "a")), ["_id_", "x:1", "b:x:1"]);
}

// ---- PostgreSQL + PostGIS: geometry, geography, WKT text and PostgreSQL's own geometric types ----------------------

type VbExpect = (Vec<crate::geo::Kind>, Option<[f64; 4]>);

/// The rows of `geo` as the map must see them: shapes (a multi value is one shape per part) and their box.
fn vb_geo_rows() -> Vec<VbExpect> {
    use crate::geo::Kind::{Line, Point, Polygon};
    vec![
        (vec![Point], Some([105.85, 21.03, 105.85, 21.03])),
        (vec![Line], Some([105.6, 21.0, 105.9, 21.1])),
        (vec![Polygon], Some([105.7, 20.9, 105.8, 21.0])),
        (vec![Point, Point], Some([105.1, 21.5, 105.2, 21.6])),
        (vec![Line, Line], Some([105.3, 21.2, 105.6, 21.5])),
        (vec![Polygon, Polygon], Some([106.0, 20.5, 106.3, 20.8])),
        (vec![Point, Line], Some([105.9, 21.65, 106.0, 21.8])),
        (vec![Point], Some([11_800_000.0, 2_400_000.0, 11_800_000.0, 2_400_000.0])),
        (vec![], None),
        (vec![], None),
        (vec![], None),
        (vec![], None),
    ]
}

fn vb_union(rows: &[VbExpect]) -> Option<[f64; 4]> {
    rows.iter().filter_map(|row| row.1).reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])])
}

fn vb_close(a: [f64; 4], b: [f64; 4]) -> bool {
    a.iter().zip(b.iter()).all(|(x, y)| (x - y).abs() < 1e-9 * (1.0 + y.abs()))
}

/// Runs `sql` (the geometry column first), then compares the whole-result map and the value panel's map of every row with
/// `rows`. Returns what differs (empty: all as expected).
fn vb_check_map(rig: &mut SqlRig<'_>, label: &str, sql: &str, rows: &[VbExpect], srid: Option<u32>) -> Vec<String> {
    let mut problems = Vec::new();
    let tab = rig.tab;
    rig.run_on(tab, sql);
    if matches!(rig.status(), crate::query::QueryStatus::Failed(_)) {
        return vec![format!("{label}: the query failed: {:?}", rig.status())];
    }
    let (native, logical) = rig.app.read_with(rig.visual, |this, _| {
        let grid = &this.workspace.runtime(tab).unwrap().grid;
        (grid.native_type(0).map(str::to_owned), grid.column_type(0).map(str::to_owned))
    });
    let first: String = live_cells(rig, 0).first().cloned().unwrap_or_default().chars().take(70).collect();
    eprintln!("[{label}] native type {native:?}, logical {logical:?}, first cell {first:?}");
    if rig.app.read_with(rig.visual, |this, _| this.workspace.runtime(tab).unwrap().grid.row_count()) != rows.len() {
        problems.push(format!("{label}: the result has the wrong number of rows"));
    }
    if !rig.app.read_with(rig.visual, |this, _| this.map_available(tab)) {
        problems.push(format!("{label}: Map is NOT offered (native {native:?}, logical {logical:?})"));
        return problems;
    }
    // The whole result.
    rig.app.update(rig.visual, |this, cx| this.toggle_map_presentation(tab, cx));
    let app = rig.app.clone();
    wait_until(rig.visual, "the map reads the result", |visual| {
        visual.update(|window, _| window.refresh());
        app.read_with(visual, |this, _| this.av().map.shown_for_test().is_some())
    });
    let set = rig.app.read_with(rig.visual, |this, _| this.av().map.shown_for_test()).unwrap();
    let total: usize = rows.iter().map(|row| row.0.len()).sum();
    eprintln!(
        "[{label}] whole result: {} shapes (expected {total}), skipped {}, first issue {:?}, srid {:?}, bounds {:?}",
        set.len(),
        set.skipped(),
        set.first_issue(),
        set.srid(),
        set.bounds()
    );
    if set.len() != total {
        problems.push(format!("{label}: whole-result feature count {} != {total}", set.len()));
    }
    if set.srid() != srid {
        problems.push(format!("{label}: srid {:?} != {srid:?}", set.srid()));
    }
    match (set.bounds(), vb_union(rows)) {
        (Some(got), Some(want)) if vb_close(got, want) => {}
        (got, want) => problems.push(format!("{label}: whole-result bounds {got:?} != {want:?}")),
    }
    for (row, (kinds, bounds)) in rows.iter().enumerate() {
        let shapes: Vec<_> = set.shapes().iter().filter(|shape| shape.row as usize == row).collect();
        let got_kinds: Vec<_> = shapes.iter().map(|shape| shape.kind).collect();
        if &got_kinds != kinds {
            problems.push(format!("{label}: row {row}: shapes {got_kinds:?} != {kinds:?}"));
        }
        let got_bounds = shapes.iter().map(|shape| shape.bbox).reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]);
        match (got_bounds, bounds) {
            (None, None) => {}
            (Some(got), Some(want)) if vb_close(got, *want) => {}
            (got, want) => problems.push(format!("{label}: row {row}: bounds {got:?} != {want:?} (x is longitude, y latitude)")),
        }
    }
    settle(rig.visual);
    // The value panel, one value at a time.
    rig.app.update(rig.visual, |this, cx| this.toggle_map_presentation(tab, cx));
    settle(rig.visual);
    for (row, (kinds, bounds)) in rows.iter().enumerate() {
        rig.app.update(rig.visual, |this, cx| {
            let position = CellPosition { row, column: 0 };
            this.select_grid_cell(tab, position);
            this.open_cell_detail_tab_at(tab, CellDetailTab::Details, Some(position), cx);
            this.set_binary_mode(tab, position, results::binary_view::BinaryMode::Map, cx);
        });
        let mut seen = None;
        for _ in 0..40 {
            settle(rig.visual);
            let view = rig.app.read_with(rig.visual, |this, _| this.av().detail_ui.geo.view_for_test());
            seen = view.and_then(|view| view.read_with(rig.visual, |map, _| map.set_for_test()));
            let reads = seen.as_ref().is_some_and(|set| set.shapes().iter().map(|shape| shape.kind).eq(kinds.iter().copied()));
            if reads && (!kinds.is_empty() || seen.is_some()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let got = seen.as_ref().map(|set| (set.shapes().iter().map(|s| s.kind).collect::<Vec<_>>(), set.bounds(), set.skipped()));
        match (&got, kinds.is_empty()) {
            (Some((got_kinds, got_bounds, skipped)), _) if got_kinds == kinds => {
                let fine = match (got_bounds, bounds) {
                    (None, None) => true,
                    (Some(got), Some(want)) => vb_close(*got, *want),
                    _ => false,
                };
                if !fine || *skipped != 0 {
                    problems.push(format!("{label}: value panel row {row}: bounds {got_bounds:?} (skipped {skipped}) != {bounds:?}"));
                }
            }
            // A NULL or an EMPTY draws nothing: the panel may not make a map at all.
            (None, true) => eprintln!("[{label}] value panel row {row}: no map (nothing to draw)"),
            _ => problems.push(format!("{label}: value panel row {row}: {got:?} != kinds {kinds:?}")),
        }
    }
    problems
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_POSTGIS_URI (a PostgreSQL with PostGIS installed, of its own)"]
fn live_verify_b_postgis_columns_draw_on_the_map(cx: &mut TestAppContext) {
    use crate::geo::Kind::{Line, Point, Polygon};
    let Ok(uri) = std::env::var("TABLEX_TEST_POSTGIS_URI") else {
        eprintln!("skipped: set TABLEX_TEST_POSTGIS_URI to a PostgreSQL with PostGIS of its own");
        return;
    };
    let schema = format!("vb_geo_{}", &uuid::Uuid::new_v4().to_simple().to_string()[..8]);
    let mut rig = SqlRig::new(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), &uri);
    let _cleanup = OaCleanup(rig.session.clone(), vec![format!("DROP SCHEMA IF EXISTS {schema} CASCADE")]);
    let session = rig.session.clone();
    let sql = |text: String| exec_confirmed(&session, &text);
    sql(format!("CREATE SCHEMA {schema}"));
    sql(format!("CREATE TABLE {schema}.geo (id int PRIMARY KEY, note text, gm geometry, gg geography, wkt text)"));
    let g = |wkt: &str, srid: u32| format!("ST_GeomFromText('{wkt}', {srid})");
    let h = |wkt: &str| format!("ST_GeogFromText('SRID=4326;{wkt}')");
    let values: Vec<(&str, u32)> = vec![
        ("POINT(105.85 21.03)", 4326),
        ("LINESTRING(105.6 21.0, 105.9 21.1)", 4326),
        ("POLYGON((105.7 20.9, 105.8 20.9, 105.8 21.0, 105.7 21.0, 105.7 20.9), (105.72 20.92, 105.78 20.92, 105.78 20.98, 105.72 20.98, 105.72 20.92))", 4326),
        ("MULTIPOINT((105.1 21.5), (105.2 21.6))", 4326),
        ("MULTILINESTRING((105.3 21.2, 105.4 21.3), (105.5 21.4, 105.6 21.5))", 4326),
        ("MULTIPOLYGON(((106.0 20.5, 106.1 20.5, 106.1 20.6, 106.0 20.6, 106.0 20.5)), ((106.2 20.7, 106.3 20.7, 106.3 20.8, 106.2 20.8, 106.2 20.7)))", 4326),
        ("GEOMETRYCOLLECTION(POINT(105.95 21.65), LINESTRING(105.9 21.7, 106.0 21.8))", 4326),
        ("POINT(11800000 2400000)", 3857),
        ("POLYGON EMPTY", 4326),
        ("POINT EMPTY", 4326),
        ("GEOMETRYCOLLECTION EMPTY", 4326),
    ];
    for (index, (wkt, srid)) in values.iter().enumerate() {
        let geography = if *srid == 4326 { h(wkt) } else { "NULL".into() };
        sql(format!("INSERT INTO {schema}.geo (id, note, gm, gg) VALUES ({}, 'plain text', {}, {geography})", index + 1, g(wkt, *srid)));
    }
    sql(format!("INSERT INTO {schema}.geo (id, note) VALUES ({}, 'plain text')", values.len() + 1));
    sql(format!("UPDATE {schema}.geo SET wkt = ST_AsText(gm)"));
    sql(format!(
        "CREATE TABLE {schema}.native (id int PRIMARY KEY, pt point, pgn polygon, pth path, bx box, sg lseg, ci circle, ln line)"
    ));
    sql(format!(
        "INSERT INTO {schema}.native VALUES \
         (1, '(105.5,21.5)', '((105.0,20.0),(105.5,20.0),(105.5,20.5),(105.0,20.5))', '[(105.0,21.0),(105.5,21.5),(106.0,21.0)]', '(106.0,22.0),(105.0,21.0)', '[(105.0,20.0),(106.0,21.0)]', '<(105.5,21.5),0.2>', '{{1,-1,0}}'), \
         (2, '(106.1,21.7)', '((106.0,20.0),(106.5,20.0),(106.25,20.5))', '((105.1,21.1),(105.2,21.3),(105.3,21.1))', '(107.0,23.0),(106.0,22.0)', '[(106.0,22.0),(107.0,23.0)]', '<(106.5,22.5),0.4>', '{{1,1,-3}}'), \
         (3, NULL, NULL, NULL, NULL, NULL, NULL, NULL)"
    ));
    eprintln!("PostGIS version: {}", oa_scalar(&mut rig, "SELECT postgis_version()"));

    let mut problems = Vec::new();

    // Which columns of a whole-table result does the Map offer?
    let tab = rig.tab;
    rig.run_on(tab, &format!("SELECT * FROM {schema}.geo ORDER BY id"));
    let offered = |rig: &SqlRig<'_>| rig.app.read_with(rig.visual, |this, _| this.map_columns(tab).iter().map(|column| column.name.clone()).collect::<Vec<_>>());
    let geo_offered = offered(&rig);
    eprintln!("columns offered for geo: {geo_offered:?}");
    if geo_offered != ["gm", "gg", "wkt"] {
        problems.push(format!("SELECT * FROM geo: the Map offers {geo_offered:?}, expected [gm, gg, wkt] (note is plain text)"));
    }
    rig.run_on(tab, &format!("SELECT * FROM {schema}.native ORDER BY id"));
    let native_offered = offered(&rig);
    eprintln!("columns offered for native: {native_offered:?}");
    let mut want = vec!["pt", "pgn", "pth", "bx", "sg", "ci"];
    if native_offered != want {
        problems.push(format!("SELECT * FROM native: the Map offers {native_offered:?}, expected {want:?} (`line` has no extent)"));
    }
    want.clear();

    let geo = vb_geo_rows();
    problems.extend(vb_check_map(&mut rig, "geometry", &format!("SELECT gm, id FROM {schema}.geo ORDER BY id"), &geo, Some(4326)));
    let mut geography = geo.clone();
    geography[7] = (vec![], None);
    problems.extend(vb_check_map(&mut rig, "geography", &format!("SELECT gg, id FROM {schema}.geo ORDER BY id"), &geography, Some(4326)));
    problems.extend(vb_check_map(&mut rig, "text ST_AsText", &format!("SELECT wkt, id FROM {schema}.geo ORDER BY id"), &geo, None));
    problems.extend(vb_check_map(&mut rig, "geometry 4326 only", &format!("SELECT gm, id FROM {schema}.geo WHERE id <= 7 ORDER BY id"), &geo[..7], Some(4326)));
    problems.extend(vb_check_map(&mut rig, "geography 4326 only", &format!("SELECT gg, id FROM {schema}.geo WHERE id <= 7 ORDER BY id"), &geo[..7], Some(4326)));

    let n = |kinds: Vec<crate::geo::Kind>, b: [f64; 4]| -> VbExpect { (kinds, Some(b)) };
    let none: VbExpect = (vec![], None);
    let native: [(&str, Vec<VbExpect>); 6] = [
        ("pt", vec![n(vec![Point], [105.5, 21.5, 105.5, 21.5]), n(vec![Point], [106.1, 21.7, 106.1, 21.7]), none.clone()]),
        ("pgn", vec![n(vec![Polygon], [105.0, 20.0, 105.5, 20.5]), n(vec![Polygon], [106.0, 20.0, 106.5, 20.5]), none.clone()]),
        ("pth", vec![n(vec![Line], [105.0, 21.0, 106.0, 21.5]), n(vec![Polygon], [105.1, 21.1, 105.3, 21.3]), none.clone()]),
        ("bx", vec![n(vec![Polygon], [105.0, 21.0, 106.0, 22.0]), n(vec![Polygon], [106.0, 22.0, 107.0, 23.0]), none.clone()]),
        ("sg", vec![n(vec![Line], [105.0, 20.0, 106.0, 21.0]), n(vec![Line], [106.0, 22.0, 107.0, 23.0]), none.clone()]),
        ("ci", vec![n(vec![Point], [105.5, 21.5, 105.5, 21.5]), n(vec![Point], [106.5, 22.5, 106.5, 22.5]), none.clone()]),
    ];
    for (column, rows) in &native {
        problems.extend(vb_check_map(&mut rig, &format!("native {column}"), &format!("SELECT {column}, id FROM {schema}.native ORDER BY id"), rows, None));
    }
    // Every problem found, at once.
    assert!(problems.is_empty(), "{} problems:\n{}", problems.len(), problems.join("\n"));
}

