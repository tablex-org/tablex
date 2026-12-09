// One slow MongoDB query must not hold up anything else in the app: other tabs of its connection, tabs of a second
// MongoDB connection, a SQLite table tab, the sidebar and the frames. Real MongoDB and SQLite drivers through the
// real host and the real tab paths.
//
//   TABLEX_TEST_MONGO_URI=mongodb://127.0.0.1:PORT   a mongod of its own, with `hang_real.tiny` (one document),
//                                                    `hang_real.slowone` (one document) and `hang_real.big`
//                                                    (about 2M documents of 40 fields, an `arrField` array)

fn isolation_mongo_uri() -> Option<String> {
    std::env::var("TABLEX_TEST_MONGO_URI").ok()
}

/// A second (or third) real connection in the same app: what the connect path records for a session.
fn isolation_add_connection(
    app: &gpui::Entity<AppRoot>,
    visual: &mut gpui::VisualTestContext,
    kind: ConnectionKind,
    handle: &std::sync::Arc<engine_driver_host::DriverHandle>,
    name: &str,
    uri: &str,
) -> String {
    let (handle, name, uri) = (handle.clone(), name.to_owned(), uri.to_owned());
    let key = app.update(visual, |this, cx| {
        let id = uuid::Uuid::new_v4();
        this.saved_connections.push(SavedConnection {
            id,
            name,
            uri: uri.clone(),
            kind,
            save_password: false,
            is_pinned: false,
            disabled: false,
            ssh_tunnel: false,
            preset: tested_preset(),
        });
        let key = id.to_string();
        let session = handle
            .connect(&engine_connect::preset::driver_connect_request(&uri, tested_preset()))
            .expect("the driver connects");
        let engine_id = session.connection_id();
        let session = std::sync::Arc::new(engine_driver_host::SharedDriverSession::new(session));
        this.driver_runtime.sessions.insert(key.clone(), session);
        this.driver_runtime.connection_ids.insert(key.clone(), engine_id);
        this.driver_runtime.capabilities.insert(key.clone(), std::sync::Arc::new(handle.capabilities().clone()));
        this.driver_ui.handles.insert(kind.driver_id().into(), handle.clone());
        this.sync_navigator_kinds(&key);
        this.driver_runtime.session_handles.insert(key.clone(), handle);
        let epoch = this.sessions.begin_connect(&key).unwrap();
        this.sessions.finish_connect(&key, epoch, Ok(()));
        this.navigator.set_connections(this.saved_connections.clone());
        this.sync_sidebar_connections(cx);
        key
    });
    settle(visual);
    key
}

/// Waits for the tab's query to end; the time it took, the longest single frame meanwhile, and how it ended.
fn isolation_wait_ready(
    app: &gpui::Entity<AppRoot>,
    visual: &mut gpui::VisualTestContext,
    tab: u64,
    limit: std::time::Duration,
) -> (std::time::Duration, std::time::Duration, String) {
    visual.dispatcher.allow_parking();
    let start = std::time::Instant::now();
    let mut longest_frame = std::time::Duration::ZERO;
    loop {
        let frame = std::time::Instant::now();
        settle(visual);
        longest_frame = longest_frame.max(frame.elapsed());
        let status = app.read_with(visual, |this, _| this.workspace.runtime(tab).map(|runtime| runtime.query.status().clone()));
        match status {
            Some(crate::query::QueryStatus::Running { .. } | crate::query::QueryStatus::Idle) | None => {}
            Some(other) => return (start.elapsed(), longest_frame, format!("{other:?}").chars().take(60).collect()),
        }
        if start.elapsed() > limit {
            return (start.elapsed(), longest_frame, "STILL RUNNING".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

fn isolation_start_find(
    app: &gpui::Entity<AppRoot>,
    visual: &mut gpui::VisualTestContext,
    key: &str,
    collection: &str,
    filter: &str,
) -> u64 {
    let (key, collection, filter) = (key.to_owned(), collection.to_owned(), filter.to_owned());
    app.update(visual, |this, cx| {
        let (tab, _) = this.workspace.open_or_activate_collection_tab(&key, "hang_real", &collection);
        let runtime = this.workspace.runtime_mut(tab).unwrap();
        runtime.mongo.filter = filter;
        runtime.mongo.mark_filter_draft();
        runtime.pagination.reset();
        this.run_tab_query_explicit(tab, cx);
        tab
    })
}

#[gpui::test]
#[ignore = "live: needs TABLEX_TEST_MONGO_URI (a mongod of its own, see the header of this file)"]
fn live_a_slow_mongo_find_holds_up_no_other_tab_or_connection(cx: &mut TestAppContext) {
    let Some(uri) = isolation_mongo_uri() else {
        eprintln!("skipped: TABLEX_TEST_MONGO_URI");
        return;
    };
    let sqlite_copy = DriverCopy::of_app(&built_driver("dbengine-sqlite", ""), cx);
    let sqlite_db = SqliteDb::new(NAV_SEED);
    let rig = SqlRig::new(cx, ConnectionKind::Mongodb, ("dbengine-mongo", "abi-v2"), &uri);
    let (app, visual) = (rig.app.clone(), rig.visual);
    let key_a = rig.key.clone();
    let key_b = isolation_add_connection(&app, visual, ConnectionKind::Mongodb, &rig.handle, "mongo-b", &uri);
    let sqlite_handle = engine_driver_host::DriverLoader
        .load_verified(&sqlite_copy.path, &driver_sha256(&sqlite_copy.path))
        .expect("the sqlite driver loads");
    let key_s = isolation_add_connection(&app, visual, ConnectionKind::Sqlite, &sqlite_handle, "sqlite-s", &sqlite_db.uri());
    let limit = std::time::Duration::from_secs(60);
    let report = |label: &str, (took, frame, status): (std::time::Duration, std::time::Duration, String)| {
        println!("{label:<44} {took:>10.1?}   longest frame {frame:>9.1?}   {status}");
        took
    };

    // Baselines, nothing else running.
    let tab = isolation_start_find(&app, visual, &key_a, "tiny", "{}");
    report("baseline: tab on A", isolation_wait_ready(&app, visual, tab, limit));
    let tab = isolation_start_find(&app, visual, &key_b, "tiny", "{}");
    report("baseline: tab on B", isolation_wait_ready(&app, visual, tab, limit));

    // The slow find: one document, a filter that sleeps 8 s for it (the find and its count each run it).
    let slow_filter = r#"{"$expr":{"$function":{"body":"function() { sleep(8000); return true }","args":[],"lang":"js"}}}"#;
    let started = std::time::Instant::now();
    // `ISOLATION_SLOW=scan`: a real full scan of `big` (a collection of 2M documents) instead of the sleep.
    let slow_tab = if std::env::var("ISOLATION_SLOW").as_deref() == Ok("scan") {
        isolation_start_find(&app, visual, &key_a, "big", r#"{"arrField":{"$in":[999999]}}"#)
    } else {
        isolation_start_find(&app, visual, &key_a, "slowone", slow_filter)
    };
    let mut frames = Vec::new();
    for _ in 0..10 {
        let frame = std::time::Instant::now();
        settle(visual);
        frames.push(frame.elapsed());
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    println!("{:<44} max {:?} of {} frames while the slow find runs", "render frames", frames.iter().max().unwrap(), frames.len());

    let mut waits = Vec::new();
    // (a) a second tab of the same connection
    let tab = isolation_start_find(&app, visual, &key_a, "tiny", r#"{"a":1}"#);
    waits.push(("tab 2 on A", report("tab 2 on connection A", isolation_wait_ready(&app, visual, tab, limit))));
    // (b) a tab on the second MongoDB connection
    let tab = isolation_start_find(&app, visual, &key_b, "tiny", r#"{"a":1}"#);
    waits.push(("tab on B", report("tab on connection B", isolation_wait_ready(&app, visual, tab, limit))));
    // (c) a SQLite table tab
    let tab = app.update(visual, |this, cx| {
        this.open_sql_table_data_tab("items", &key_s, "main", "main", "items", cx);
        this.workspace.active_tab().map(|tab| tab.id).unwrap()
    });
    waits.push(("sqlite tab", report("table tab on SQLite", isolation_wait_ready(&app, visual, tab, limit))));
    // (d) the sidebar: expand the connections
    for (label, key) in [("expand A", &key_a), ("expand B", &key_b), ("expand SQLite", &key_s)] {
        let id = NavigatorNodeId::Connection { connection: key.clone() };
        let began = std::time::Instant::now();
        app.update(visual, |this, cx| {
            let row = this.navigator.visible_rows().into_iter().find(|row| row.id == id).expect("the connection row");
            this.handle_navigator_disclosure(&row, cx);
        });
        let app2 = app.clone();
        let id2 = id.clone();
        wait_until(visual, "the children of a connection", |visual| {
            app2.read_with(visual, |this, _| this.navigator.has_loaded_children(&id2))
        });
        let took = began.elapsed();
        println!("{label:<44} {took:>10.1?}");
        waits.push((label, took));
    }
    // (e) typing in the filter bar of the slow tab: the draft changes and the frame is drawn
    let began = std::time::Instant::now();
    app.update(visual, |this, _| {
        let runtime = this.workspace.runtime_mut(slow_tab).unwrap();
        runtime.mongo.filter = r#"{"typed":"while it runs"}"#.into();
        runtime.mongo.mark_filter_draft();
    });
    settle(visual);
    println!("{:<44} {:>10.1?}", "type in the filter bar + frame", began.elapsed());
    waits.push(("filter bar", began.elapsed()));

    let slow = isolation_wait_ready(&app, visual, slow_tab, limit);
    println!("the slow tab ended after {:?}: {}", started.elapsed(), slow.2);
    for (label, took) in waits {
        assert!(took < std::time::Duration::from_secs(3), "{label} waited {took:?} while a slow find ran on connection A");
    }
    drop(sqlite_db);
}

/// The slow part of a tab load can be the total count: a find that fills its page at once still waits for a full scan to
/// count the documents. The filter matches the first 200 documents by `_id` and runs a sleeping function for every other
/// one, so the find answers at once and the count would take for ever.
#[gpui::test]
#[ignore = "live: needs TABLEX_TEST_MONGO_URI (a mongod of its own, see the header of this file)"]
fn live_a_find_that_fills_its_page_at_once_does_not_wait_for_the_total_count(cx: &mut TestAppContext) {
    let Some(uri) = isolation_mongo_uri() else {
        eprintln!("skipped: TABLEX_TEST_MONGO_URI");
        return;
    };
    let rig = SqlRig::new(cx, ConnectionKind::Mongodb, ("dbengine-mongo", "abi-v2"), &uri);
    let (app, visual) = (rig.app.clone(), rig.visual);
    let filter = r#"{"$or":[{"_id":{"$lt":200}},{"$expr":{"$function":{"body":"function() { sleep(1); return true }","args":[],"lang":"js"}}}]}"#;
    let tab = isolation_start_find(&app, visual, &rig.key, "big", filter);
    let (took, frame, status) = isolation_wait_ready(&app, visual, tab, std::time::Duration::from_secs(30));
    println!("find that fills its page at once, count that never ends: tab ready after {took:?} (longest frame {frame:?}) {status}");
    assert!(
        took < std::time::Duration::from_secs(8),
        "the first page waited {took:?} ({status}): the tab stays Running until the total count has scanned the collection"
    );
    let exact = app.read_with(visual, |this, _| this.workspace.runtime(tab).unwrap().pagination.exact_total_count());
    assert_eq!(exact, None, "the total is not known, and is not shown as if it were");
}
