// "Copy to Database…" of Redis keys (`redis_copy`): the dialog against the fixture, and whole copies between real servers. The pages, the
// dump that is refused and the stop are tested in `redis_copy::job`.

use super::redis_copy::{CopySource, Keys};

fn open_copy(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, source: CopySource) {
    visual.update(|window, cx| app.update(cx, |this, cx| this.open_redis_copy(source, window, cx)));
    settle(visual);
}

#[gpui::test]
fn the_copy_dialog_names_what_it_copies_and_refuses_the_database_it_reads(cx: &mut TestAppContext) {
    let (app, visual) = redis_scenario_app(cx);
    let source = CopySource { connection: crate::ui_fixture::REDIS_ID.into(), db: "0".into(), keys: Keys::Matching(crate::redis::KeyFilter { pattern: "user:*".into(), ..Default::default() }) };
    open_copy(&app, visual, source);
    assert!(visual.debug_bounds("redis-copy-target").is_some() && visual.debug_bounds("redis-copy-exists").is_some());
    fill_field(visual, "redis-copy-db", "0");
    click_button(visual, "redis-copy-start");
    assert!(visual.debug_bounds("redis-copy-error").is_some(), "the same database");
    fill_field(visual, "redis-copy-db", "one");
    click_button(visual, "redis-copy-start");
    assert!(visual.debug_bounds("redis-copy-error").is_some() && visual.debug_bounds("redis-copy-stop").is_none(), "not a number");
    click_button(visual, "redis-copy-close");
    assert!(visual.debug_bounds("redis-copy").is_none());
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_REDIS_URI and TABLEX_TEST_REDIS_OLD_URI"]
fn live_redis_a_namespace_is_copied_to_another_database_and_to_an_older_server(cx: &mut TestAppContext) {
    let (Some(uri), Ok(old)) = (redis_uri(), std::env::var("TABLEX_TEST_REDIS_OLD_URI")) else {
        eprintln!("skipped: TABLEX_TEST_REDIS_OLD_URI is not set");
        return;
    };
    let mut rig = SqlRig::new(cx, ConnectionKind::Redis, REDIS_DRIVER, &uri);
    let prefix = format!("{REDIS_PREFIX}copy:{}", std::process::id());
    for n in 0..1_200 {
        assert!(redis_exec(&rig.session, &format!("SET {prefix}:{n} value-{n}")));
    }
    assert!(redis_exec(&rig.session, &format!("ZADD {prefix}:scores 1.5 a")));
    let source = CopySource { connection: rig.key.clone(), db: REDIS_DB.to_string(), keys: Keys::Matching(crate::redis::KeyFilter { pattern: format!("{prefix}:*"), ..Default::default() }) };
    let counts = |rig: &mut SqlRig<'_>| rig.app.read_with(rig.visual, |this, _| this.last_redis_copy.clone());
    let copy = |rig: &mut SqlRig<'_>, source: CopySource| {
        open_copy(&rig.app.clone(), rig.visual, source);
        rig.app.update(rig.visual, |this, _| this.last_redis_copy = None);
        rig.click("redis-copy-start");
        let app = rig.app.clone();
        wait_until(rig.visual, "the copy to end", |visual| app.read_with(visual, |this, _| this.last_redis_copy.is_some()));
        settle(rig.visual);
        let counts = counts(rig).unwrap();
        rig.click("redis-copy-close");
        counts
    };
    // The next database of the same server; the second time everything is there.
    let first = copy(&mut rig, source.clone());
    assert_eq!((first.copied, first.skipped, first.failed), (1_201, 0, 0), "{first:?}");
    let again = copy(&mut rig, source.clone());
    assert_eq!((again.copied, again.skipped, again.failed), (0, 1_201, 0), "{again:?}");
    // An older server takes no dump of this one: chosen by itself once it is connected.
    let (_, older) = dt_add_connection(&mut rig, ConnectionKind::Redis, REDIS_DRIVER, &format!("{}/{REDIS_DB}", old.trim_end_matches('/')), "older");
    let crossed = copy(&mut rig, source);
    assert_eq!((crossed.copied, crossed.failed), (1_201, 0), "{crossed:?}");
    assert_eq!(redis_get(&older, &format!("GET {prefix}:7")).as_deref(), Some("value-7"));
    for (session, db) in [(rig.session.clone(), REDIS_DB), (rig.session.clone(), REDIS_DB + 1), (older, REDIS_DB)] {
        let keys: Vec<String> = (0..1_200).map(|n| format!("{prefix}:{n}")).chain([format!("{prefix}:scores")]).map(|key| crate::redis::encode_key(key.as_bytes())).collect();
        let operation = session.begin_operation().unwrap();
        let request = engine_driver_api::MutationRequest { operation_id: operation.id(), kind: "delete_keys".into(), database: Some(db.to_string()), object: None, identity: serde_json::json!({ "db": db }), payload: serde_json::json!({ "keys_raw": keys }) };
        session.mutate(&operation, request).expect("the test keys are removed");
    }
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_REDIS_URI"]
fn live_redis_the_count_beside_a_database_follows_new_copied_and_deleted_keys(cx: &mut TestAppContext) {
    // Two databases no other test writes to.
    const FROM: u32 = 9;
    const TO: u32 = 10;
    let Some(uri) = redis_uri() else { return };
    let mut rig = RedisRig::new(cx, &uri);
    let connection = rig.rig.key.clone();
    let session = rig.rig.session.clone();
    let clear = || {
        for db in [FROM, TO] {
            let operation = session.begin_operation().unwrap();
            let keys: Vec<String> = ["count:a", "count:b"].iter().map(|key| crate::redis::encode_key(key.as_bytes())).collect();
            let request = engine_driver_api::MutationRequest { operation_id: operation.id(), kind: "delete_keys".into(), database: Some(db.to_string()), object: None, identity: serde_json::json!({ "db": db }), payload: serde_json::json!({ "keys_raw": keys }) };
            session.mutate(&operation, request).expect("the test keys are removed");
        }
    };
    clear();
    rig.rig.expand(&connection_node(&connection));
    let shows = |rig: &mut RedisRig<'_>, label: String| {
        for _ in 0..300 {
            settle(rig.rig.visual);
            if rig.visible_labels().contains(&label) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("no {label}: {:?}", rig.visible_labels());
    };
    shows(&mut rig, format!("db{FROM} (0 keys)"));
    // Two keys made in the empty database: it counts them and opens.
    for key in ["count:a", "count:b"] {
        let (key_raw, db, c) = (crate::redis::encode_key(key.as_bytes()), FROM.to_string(), connection.clone());
        let (_, edit, _) = super::redis::new_key_edit(&[key, "string", "", "x", ""].map(String::from)).expect("valid dialog values");
        rig.rig.app.update(rig.rig.visual, |this, cx| {
            let d = db.clone();
            this.run_redis_edit(&connection, &db, &key_raw, edit, Box::new(move |this, _, cx| this.reload_redis_database(&c, &d, cx)), cx);
        });
        let made = if key == "count:a" { 1 } else { 2 };
        shows(&mut rig, format!("db{FROM} ({made} keys)"));
    }
    shows(&mut rig, "count (2)".into());
    // Copied: the other database counts them too, and the first stays open.
    let source = CopySource { connection: connection.clone(), db: FROM.to_string(), keys: Keys::Matching(crate::redis::KeyFilter::default()) };
    open_copy(&rig.rig.app.clone(), rig.rig.visual, source);
    fill_field(rig.rig.visual, "redis-copy-db", &TO.to_string());
    rig.rig.click("redis-copy-start");
    shows(&mut rig, format!("db{TO} (2 keys)"));
    rig.rig.click("redis-copy-close");
    shows(&mut rig, format!("db{FROM} (2 keys)"));
    assert!(rig.visible_labels().iter().filter(|label| *label == "count (2)").count() >= 1, "{:?}", rig.visible_labels());
    // Deleted from its menu: one less.
    let key_raw = crate::redis::encode_key(b"count:a");
    rig.rig.app.clone().update_in(rig.rig.visual, |this, window, cx| this.confirm_delete_redis_key_named(&connection, &TO.to_string(), &key_raw, "count:a", window, cx));
    settle(rig.rig.visual);
    rig.rig.click("redis-form-ok");
    shows(&mut rig, format!("db{TO} (1 keys)"));
    clear();
}
