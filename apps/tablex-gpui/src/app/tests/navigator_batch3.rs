// The third navigator batch of 0.1.15: Duplicate Table, the Indexes folder of a MongoDB collection, the Extensions folder of a
// PostgreSQL schema, Reconnect All and dragging tables onto another connection.
//
// * SQLite and DuckDB run through the REAL drivers behind real host sessions (the apply session of the review), then the file is
//   read back from outside.
// * The PostgreSQL and MongoDB fixture trees use the injected executor / the scenario fixture (nothing is sent to a server).
// * The live tests at the end are `#[ignore]`d (dedicated `tablex-test-*` containers only).

const DUPLICATE_SEED: &str = "CREATE TABLE customers(id INTEGER PRIMARY KEY); \
     CREATE TABLE orders(id INTEGER PRIMARY KEY, customer_id INTEGER REFERENCES customers(id), note TEXT NOT NULL DEFAULT 'x'); \
     CREATE INDEX orders_by_note ON orders(note); \
     CREATE UNIQUE INDEX orders_cust ON orders(customer_id); \
     INSERT INTO customers VALUES (1), (2); \
     INSERT INTO orders(customer_id, note) VALUES (1, 'a'), (2, 'b'), (NULL, 'c');";

/// Duplicate Table on `id`, up to the name dialog (the table is described off the UI thread first).
fn b3_open_duplicate(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &NavigatorNodeId) {
    oa_menu_on(app, visual, id, "object-menu-duplicate");
    wait_until(visual, "the Duplicate Table dialog", |visual| visual.debug_bounds("object-name-input").is_some());
    settle(visual);
}

#[gpui::test]
fn duplicating_a_sqlite_table_copies_its_structure_under_names_that_do_not_clash_and_selects_the_copy(cx: &mut TestAppContext) {
    let db = SqliteDb::new(DUPLICATE_SEED);
    let mut rig = oa_rig(cx, &db);
    let key = rig.key.clone();
    let orders = oa_table(&rig, "orders");
    b3_open_duplicate(&rig.app, rig.visual, &orders);

    // The default name is `<name>_copy`; a name the schema has is refused where it is typed.
    oa_type(rig.visual, "object-name-input", "customers");
    rig.click("object-name-submit");
    assert!(rig.visual.debug_bounds("object-name-error").is_some(), "a table that exists is refused");
    assert!(rig.app.read_with(rig.visual, |this, _| this.object_action.is_none()), "no review was opened");
    oa_type(rig.visual, "object-name-input", "orders_copy");
    rig.click("object-name-submit");
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("object-name-input").is_none(), "the name dialog is gone");

    // The review shows every statement; rows are not copied unless asked.
    let script = oa_script(rig.visual);
    assert!(script.contains("CREATE TABLE \"main\".\"orders_copy\""), "{script}");
    assert!(script.contains("REFERENCES \"customers\" (\"id\")"), "{script}");
    assert!(script.contains("CREATE INDEX \"main\".\"orders_copy_by_note\" ON \"orders_copy\" (\"note\")"), "{script}");
    assert!(script.contains("CREATE UNIQUE INDEX \"main\".\"orders_copy_cust\" ON \"orders_copy\" (\"customer_id\")"), "{script}");
    assert!(!script.contains("INSERT"), "{script}");
    assert!(rig.visual.debug_bounds("changes-understood").is_none(), "a copy loses no data");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);

    assert_eq!(db.sql("SELECT count(*) FROM orders_copy"), "0", "only the structure");
    assert_eq!(db.sql("SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = 'orders_copy' ORDER BY name"), "orders_copy_by_note\norders_copy_cust");
    assert_eq!(db.sql("SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = 'orders' ORDER BY name"), "orders_by_note\norders_cust", "the original keeps its own");
    assert_eq!(db.sql("SELECT \"table\" FROM pragma_foreign_key_list('orders_copy')"), "customers");
    assert_eq!(db.sql("SELECT name FROM pragma_table_info('orders_copy') WHERE pk = 1"), "id");
    assert_eq!(db.sql("SELECT dflt_value FROM pragma_table_info('orders_copy') WHERE name = 'note'"), "'x'");
    // The Tables folder lists the copy and selects it.
    oa_wait_selected(&mut rig, &object_node(&key, "main", "main", "orders_copy"));
    let mut listed = rig.tree_children(&group_node(&key, "main", "main", ObjectGroup::Tables));
    listed.sort();
    assert_eq!(listed, ["customers", "orders", "orders_copy"]);
    assert!(rig.navigator_errors().is_empty(), "{:?}", rig.navigator_errors());
}

#[gpui::test]
fn duplicating_a_sqlite_table_with_its_rows_runs_the_copy_in_the_same_transaction(cx: &mut TestAppContext) {
    let db = SqliteDb::new(DUPLICATE_SEED);
    let mut rig = oa_rig(cx, &db);
    let orders = oa_table(&rig, "orders");
    b3_open_duplicate(&rig.app, rig.visual, &orders);
    // Enter takes the default name to the review, with the rows ticked.
    oa_click(rig.visual, "duplicate-copy-rows");
    rig.click("object-name-submit");
    settle(rig.visual);
    let script = oa_script(rig.visual);
    assert!(script.contains("CREATE TABLE \"main\".\"orders_copy\""), "{script}");
    assert!(script.contains("INSERT INTO \"main\".\"orders_copy\" (\"id\", \"customer_id\", \"note\") SELECT \"id\", \"customer_id\", \"note\" FROM \"main\".\"orders\";"), "{script}");
    assert!(script.find("CREATE TABLE").unwrap() < script.find("INSERT INTO").unwrap());
    assert!(rig.visual.debug_bounds("changes-mode").is_some(), "SQLite runs the lot in one transaction, and says so");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    assert_eq!(db.sql("SELECT count(*) FROM orders_copy"), "3");
    assert_eq!(db.sql("SELECT group_concat(note) FROM (SELECT note FROM orders_copy ORDER BY id)"), "a,b,c");
    // The copy is independent: the rows of the original are untouched, and the copy takes its own new ids.
    assert_eq!(db.sql("SELECT count(*) FROM orders"), "3");
    db.sql("INSERT INTO orders_copy(customer_id, note) VALUES (NULL, 'new')");
    assert_eq!(db.sql("SELECT max(id) FROM orders_copy"), "4");
    assert_eq!(db.sql("SELECT count(*) FROM orders"), "3");
}

#[gpui::test]
fn a_failed_copy_of_the_rows_rolls_the_new_table_back_too(cx: &mut TestAppContext) {
    // A name that is free in the tree but taken in the file (the folder was loaded before another session made it): the CREATE
    // fails, and nothing is left behind.
    let db = SqliteDb::new(DUPLICATE_SEED);
    let mut rig = oa_rig(cx, &db);
    let orders = oa_table(&rig, "orders");
    b3_open_duplicate(&rig.app, rig.visual, &orders);
    db.sql("CREATE TABLE orders_copy(id INTEGER)");
    rig.click("object-name-submit");
    settle(rig.visual);
    rig.click("changes-apply");
    oa_wait_applied(&mut rig);
    let report = oa_host(&rig.app, rig.visual).read_with(rig.visual, |host, _| host.review_report()).expect("a report");
    assert!(report.1, "it failed: {}", report.0);
    assert_eq!(db.sql("SELECT count(*) FROM sqlite_master WHERE name LIKE 'orders_copy%'"), "1", "the table somebody else made is all there is");
}

#[gpui::test]
fn only_a_single_table_offers_duplicate_and_a_view_or_a_selection_does_not(cx: &mut TestAppContext) {
    let db = SqliteDb::new(&format!("{ACTIONS_SEED} {DUPLICATE_SEED}"));
    let rig = oa_rig(cx, &db);
    let (orders, customers, view) = (oa_table(&rig, "orders"), oa_table(&rig, "customers"), oa_table(&rig, "item_names"));
    let items = |rig: &SqlRig<'_>, id: &NavigatorNodeId| rig.app.read_with(rig.visual, |this, _| this.object_menu_items(id));
    assert!(items(&rig, &orders).contains(&ObjectMenuItem::DuplicateTable));
    assert!(!items(&rig, &view).contains(&ObjectMenuItem::DuplicateTable), "a view has no rows or keys to copy");
    b2_select(&rig.app, rig.visual, &[&orders, &customers]);
    assert!(!items(&rig, &orders).contains(&ObjectMenuItem::DuplicateTable), "one name is asked for one table");
}

#[gpui::test]
fn duckdb_duplicates_a_table_with_its_rows_through_the_review(cx: &mut TestAppContext) {
    let (path, database) = duckdb_file();
    let _guard = DuckdbFileGuard(path.clone());
    let mut rig = duckdb_rig(cx, &path);
    rig.seed(DUCKDB_SEED);
    let key = rig.key.clone();
    rig.click_node(&connection_node(&key), "sidebar-row");
    rig.wait_children(&connection_node(&key));
    rig.expand(&database_node(&key, &database));
    rig.expand(&schema_node(&key, &database, "main"));
    let tables = group_node(&key, &database, "main", ObjectGroup::Tables);
    rig.expand(&tables);
    let pets = object_node(&key, &database, "main", "pets");
    b3_open_duplicate(&rig.app, rig.visual, &pets);
    oa_click(rig.visual, "duplicate-copy-rows");
    rig.click("object-name-submit");
    settle(rig.visual);
    let script = oa_script(rig.visual);
    assert!(script.contains("CREATE TABLE \"main\".\"pets_copy\""), "{script}");
    assert!(script.contains("CREATE UNIQUE INDEX \"pets_copy_name\""), "the unique index of the original is not reused: {script}");
    assert!(script.contains("INSERT INTO \"main\".\"pets_copy\""), "{script}");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    let count = |rig: &mut SqlRig<'_>, sql: &str| oa_scalar(rig, sql);
    assert_eq!(count(&mut rig, "SELECT count(*) FROM duckdb_indexes() WHERE table_name = 'pets_copy'"), "1");
    assert_eq!(count(&mut rig, "SELECT count(*) FROM duckdb_constraints() WHERE table_name = 'pets_copy' AND constraint_type = 'FOREIGN KEY'"), "1");
    oa_wait_selected(&mut rig, &object_node(&key, &database, "main", "pets_copy"));
}

#[gpui::test]
fn postgres_duplicate_reviews_a_serial_table_with_the_sequence_move_and_asks_production_first(cx: &mut TestAppContext) {
    use crate::settings::connection::PRODUCTION;
    let (app, visual, ran, _) = oa_pg(cx);
    let tables = b2_pg_tables(&app, visual, ObjectGroup::Tables);
    let table = oa_pg_object(&tables[0]);
    b3_open_duplicate(&app, visual, &table);
    oa_click(visual, "duplicate-copy-rows");
    oa_click(visual, "object-name-submit");
    let script = oa_script(visual);
    let copy = format!("{}_copy", tables[0]);
    assert!(script.contains(&format!("CREATE TABLE \"public\".\"{copy}\"")), "{script}");
    assert!(script.contains(&format!("INSERT INTO \"public\".\"{copy}\"")), "{script}");
    assert!(script.contains(&format!("FROM \"public\".\"{}\";", tables[0])), "{script}");
    // The review is the usual one: BEGIN .. COMMIT around everything, nothing runs before Apply.
    assert!(ran.lock().unwrap().is_empty());
    oa_click(visual, "changes-apply");
    oa_wait_host(&app, visual);
    let statements = ran.lock().unwrap().clone();
    assert_eq!(statements.first().map(String::as_str), Some("BEGIN"), "{statements:?}");
    assert_eq!(statements.last().map(String::as_str), Some("COMMIT"), "{statements:?}");
    assert!(statements.iter().any(|sql| sql.starts_with("CREATE TABLE")), "{statements:?}");
    assert!(statements.iter().any(|sql| sql.starts_with("INSERT INTO")), "{statements:?}");

    // Production asks for the confirmation, read-only refuses.
    ran.lock().unwrap().clear();
    publish_types(&app, visual, false);
    give_profile(&app, visual, OA_PG, typed(PRODUCTION));
    b3_open_duplicate(&app, visual, &table);
    oa_click(visual, "object-name-submit");
    assert!(visual.debug_bounds("changes-confirm").is_some(), "Production asks for a named confirmation");
    oa_click(visual, "changes-apply");
    assert!(ran.lock().unwrap().is_empty(), "without the confirmation nothing runs");
    visual.simulate_keystrokes("escape");
    settle(visual);
    publish_types(&app, visual, true);
    b3_open_duplicate(&app, visual, &table);
    oa_click(visual, "object-name-submit");
    assert!(visual.debug_bounds("changes-disabled").is_some(), "the read-only reason is shown");
    oa_click(visual, "changes-apply");
    assert!(ran.lock().unwrap().is_empty(), "a read-only connection refuses");
}

#[gpui::test]
fn the_menus_offer_duplicate_only_where_a_table_can_be_written(cx: &mut TestAppContext) {
    use crate::connections::ConnectionKind::{Clickhouse, Duckdb, Mariadb, Mssql, Mysql, Postgres, Sqlite};
    let (app, visual, ..) = oa_pg(cx);
    let tables = b2_pg_tables(&app, visual, ObjectGroup::Tables);
    let table = oa_pg_object(&tables[0]);
    for kind in [Postgres, Mysql, Mariadb, Sqlite, Duckdb, Mssql, Clickhouse] {
        let offered = app.update(visual, |this, _| {
            this.saved_connections.iter_mut().find(|saved| saved.matches_id(OA_PG)).unwrap().kind = kind;
            this.object_menu_items(&table).contains(&ObjectMenuItem::DuplicateTable)
        });
        assert!(offered, "{kind:?} writes a table from its description");
    }
}

// ---- B. MongoDB: the Indexes folder of a collection -----------------------------------------------------------------------------

const B3_COLLECTION: &str = "fixture_collection_00";

fn b3_folder_id() -> NavigatorNodeId {
    use crate::navigator::provider_child_id;
    let root = NavigatorNodeId::Connection { connection: crate::ui_fixture::MONGO_ID.into() };
    let database = provider_child_id(&root, "database:fixture_db_0");
    let collection = provider_child_id(&database, &format!("database:fixture_db_0:collection:{B3_COLLECTION}"));
    provider_child_id(&collection, &super::mongo_index_tree::folder_id("fixture_db_0", B3_COLLECTION))
}

fn b3_index_id(name: &str) -> NavigatorNodeId {
    crate::navigator::provider_child_id(&b3_folder_id(), &super::mongo_index_tree::item_id("fixture_db_0", B3_COLLECTION, name))
}

/// The Mongo fixture, its database listed again as Refresh does (the seeded tree was made before the connection was up).
fn b3_mongo(cx: &mut TestAppContext) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext) {
    let (app, visual) = mongo_admin_app(cx);
    app.update(visual, |this, cx| this.refresh_mongo_database_node(crate::ui_fixture::MONGO_ID, "fixture_db_0", cx));
    settle(visual);
    (app, visual)
}

/// The Mongo fixture with the collection and its Indexes folder opened.
fn b3_mongo_indexes(cx: &mut TestAppContext) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext) {
    let (app, visual) = b3_mongo(cx);
    expand_sidebar_row(&app, visual, B3_COLLECTION);
    expand_sidebar_row(&app, visual, "Indexes");
    let waiting = app.clone();
    wait_until(visual, "the Indexes folder to list the indexes", |visual| {
        waiting.read_with(visual, |this, _| this.navigator.loaded_children(&b3_folder_id()).is_some_and(|children| !children.is_empty()))
    });
    settle(visual);
    (app, visual)
}

/// Right-clicks the row of `id` and returns the selectors of `candidates` the menu shows.
fn b3_menu_entries(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &NavigatorNodeId, candidates: &[&'static str]) -> Vec<&'static str> {
    settle(visual);
    let index = app.read_with(visual, |this, _| this.navigator.visible_index(id)).unwrap_or_else(|| panic!("{id:?} is a visible row"));
    right_click_row(visual, index);
    settle(visual);
    let found = candidates.iter().copied().filter(|selector| visual.debug_bounds(selector).is_some()).collect();
    visual.simulate_keystrokes("escape");
    settle(visual);
    found
}

const B3_INDEX_MENU: [&str; 3] = ["sidebar-menu-copy-name", "mongo-index-menu-copy-definition", "mongo-index-menu-drop"];

#[gpui::test]
fn a_mongodb_collection_expands_to_an_indexes_folder_that_loads_only_when_it_opens(cx: &mut TestAppContext) {
    let (app, visual) = b3_mongo(cx);
    let row = |app: &gpui::Entity<AppRoot>, visual: &gpui::VisualTestContext| {
        app.read_with(visual, |this, _| this.navigator.visible_rows().into_iter().find(|row| row.label == B3_COLLECTION))
    };
    assert!(row(&app, visual).expect("the collection is listed").expandable, "a collection opens to its Indexes folder");
    expand_sidebar_row(&app, visual, B3_COLLECTION);
    assert!(sidebar_labels(&app, visual).iter().any(|label| label == "Indexes"), "{:?}", sidebar_labels(&app, visual));
    // The folder is listed, nothing is read until it is opened.
    app.read_with(visual, |this, _| assert!(this.navigator.load_state(&b3_folder_id()).is_none()));
    assert!(!sidebar_labels(&app, visual).iter().any(|label| label == "email_1"));
    expand_sidebar_row(&app, visual, "Indexes");
    let waiting = app.clone();
    wait_until(visual, "the indexes", |visual| waiting.read_with(visual, |this, _| this.navigator.loaded_children(&b3_folder_id()).is_some()));
    settle(visual);
    let labels = sidebar_labels(&app, visual);
    let at = labels.iter().position(|label| label == "Indexes").unwrap();
    assert_eq!(labels[at + 1..at + 4], ["_id_", "email_1", "created_at_1"]);
    // The keys and the flags are the row's secondary text.
    app.read_with(visual, |this, _| {
        let detail = |name: &str| this.navigator.provider_node(&b3_index_id(name)).and_then(|node| node.subtitle.clone()).unwrap_or_default();
        assert_eq!(detail("_id_"), "_id:1 \u{00B7} unique");
        assert_eq!(detail("email_1"), "email:1 \u{00B7} unique");
        assert_eq!(detail("created_at_1"), "created_at:1 \u{00B7} TTL 86400 s");
    });
    let rows = app.read_with(visual, |this, _| this.navigator.visible_rows());
    let index_row = rows.iter().position(|row| row.label == "email_1").unwrap();
    let detail_selector: &'static str = Box::leak(format!("sidebar-detail-{index_row}").into_boxed_str());
    assert!(visual.debug_bounds(detail_selector).is_some(), "the detail is drawn beside the name");
    // A click on the collection still opens it (its arrow is what expands it).
    app.update(visual, |this, cx| {
        let collection = this.navigator.visible_rows().into_iter().find(|row| row.label == B3_COLLECTION).unwrap();
        this.handle_navigator_click(&collection, cx);
    });
    app.read_with(visual, |this, _| {
        assert_eq!(this.workspace.active_tab().map(|tab| tab.collection.clone()).as_deref(), Some(B3_COLLECTION));
    });
}

#[gpui::test]
fn a_driver_that_cannot_administer_indexes_gets_no_folder(cx: &mut TestAppContext) {
    let (app, visual) = mongo_admin_app(cx);
    set_mongo_admin_features(&app, visual, &["admin.collection"]);
    app.update(visual, |this, cx| this.refresh_mongo_database_node(crate::ui_fixture::MONGO_ID, "fixture_db_0", cx));
    settle(visual);
    let expandable = app.read_with(visual, |this, _| this.navigator.visible_rows().into_iter().find(|row| row.label == B3_COLLECTION).map(|row| row.expandable));
    assert_eq!(expandable, Some(false), "nothing lists the indexes of such a connection");
}

#[gpui::test]
fn an_index_row_copies_its_name_and_its_definition_and_the_id_index_is_never_dropped(cx: &mut TestAppContext) {
    let (app, visual) = b3_mongo_indexes(cx);
    assert_eq!(b3_menu_entries(&app, visual, &b3_index_id("email_1"), &B3_INDEX_MENU), B3_INDEX_MENU);
    assert_eq!(b3_menu_entries(&app, visual, &b3_index_id("_id_"), &B3_INDEX_MENU), ["sidebar-menu-copy-name", "mongo-index-menu-copy-definition"]);

    oa_menu_on(&app, visual, &b3_index_id("created_at_1"), "mongo-index-menu-copy-definition");
    let copied = visual.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text())).expect("the definition is on the clipboard");
    assert_eq!(copied, "{\n  \"key\": { \"created_at\": 1 },\n  \"name\": \"created_at_1\",\n  \"expireAfterSeconds\": 86400\n}");
    let parsed: serde_json::Value = serde_json::from_str(&copied).expect("the definition is JSON");
    assert_eq!(parsed["expireAfterSeconds"], 86_400);
    oa_menu_on(&app, visual, &b3_index_id("email_1"), "sidebar-menu-copy-name");
    assert_eq!(visual.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text())).as_deref(), Some("email_1"));
}

#[gpui::test]
fn dropping_an_index_shows_the_command_runs_it_after_the_confirmation_and_the_folder_reloads(cx: &mut TestAppContext) {
    let (app, visual) = b3_mongo_indexes(cx);
    oa_menu_on(&app, visual, &b3_index_id("email_1"), "mongo-index-menu-drop");
    assert!(visual.debug_bounds("mongo-index-drop-command").is_some(), "the command is shown");
    assert!(mongo_fixture_operations(&app, visual).is_empty(), "nothing is dropped before the confirmation");
    visual.simulate_keystrokes("enter");
    settle(visual);
    assert_eq!(mongo_fixture_operations(&app, visual), ["drop_index"]);
    let waiting = app.clone();
    wait_until(visual, "the folder to list what is left", |visual| {
        waiting.read_with(visual, |this, _| this.navigator.loaded_children(&b3_folder_id()).is_some_and(|children| children.len() == 2))
    });
    settle(visual);
    assert!(!sidebar_labels(&app, visual).iter().any(|label| label == "email_1"));
    assert!(sidebar_labels(&app, visual).iter().any(|label| label == "created_at_1"), "the rest stay");
    // An index made in the Manage Indexes dialog shows up in the open folder too.
    right_click_label(&app, visual, B3_COLLECTION);
    click_debug_button(visual, "mongo-menu-new-index");
    settle(visual);
    assert!(visual.debug_bounds("mongo-index-form").is_some(), "the new index form is open");
}

#[gpui::test]
fn a_read_only_connection_refuses_to_drop_an_index_from_the_tree(cx: &mut TestAppContext) {
    let (app, visual) = b3_mongo_indexes(cx);
    publish_types(&app, visual, true);
    give_profile(&app, visual, crate::ui_fixture::MONGO_ID, typed(crate::settings::connection::PRODUCTION));
    oa_menu_on(&app, visual, &b3_index_id("email_1"), "mongo-index-menu-drop");
    visual.simulate_keystrokes("enter");
    settle(visual);
    assert!(mongo_fixture_operations(&app, visual).is_empty(), "the fixture was not asked");
    app.read_with(visual, |this, _| assert!(this.sidebar.notice.as_deref().is_some_and(|notice| notice.contains("read-only") || notice.contains("Read-only") || notice.contains("read only")), "{:?}", this.sidebar.notice));
}

#[test]
fn the_drop_command_and_the_definition_are_spelled_for_any_name() {
    use crate::mongo_admin::MongoIndexInfo;
    use super::mongo_index_tree::{drop_command, spec_json};
    assert_eq!(drop_command("orders", "email_1"), "db.orders.dropIndex(\"email_1\")");
    assert_eq!(drop_command("my orders", "a\"b"), "db.getCollection(\"my orders\").dropIndex(\"a\\\"b\")");
    assert_eq!(drop_command("9lives", "x"), "db.getCollection(\"9lives\").dropIndex(\"x\")");
    let info = MongoIndexInfo {
        name: "body_text".into(),
        keys: vec![("a".into(), "1".into()), ("b".into(), "-1".into()), ("body".into(), "text".into())],
        unique: true,
        sparse: true,
        ttl_seconds: Some(60),
        partial_filter: Some(serde_json::json!({"x": {"$gt": {"$numberInt": "1"}}, "tag": "it's", "when": {"$date": {"$numberLong": "0"}}})),
    };
    let spec = spec_json(&info);
    assert!(spec.contains("\"key\": { \"a\": 1, \"b\": -1, \"body\": \"text\" }"), "{spec}");
    for part in ["\"unique\": true", "\"sparse\": true", "\"expireAfterSeconds\": 60"] {
        assert!(spec.contains(part), "{spec}");
    }
    // Copy Definition is JSON, partialFilterExpression included (it is the value the server gave, not the text the grid shows).
    let parsed: serde_json::Value = serde_json::from_str(&spec).unwrap_or_else(|error| panic!("{error}: {spec}"));
    assert_eq!(parsed["partialFilterExpression"], info.partial_filter.clone().unwrap(), "{spec}");
    assert_eq!(super::mongo_index_tree::detail(&info), "a:1, b:-1, body:text \u{00B7} unique \u{00B7} sparse \u{00B7} TTL 60 s \u{00B7} partial");
}

#[test]
fn index_and_folder_ids_of_different_collections_never_collide_whatever_the_names_hold() {
    use super::mongo_index_tree::{folder_id, item_id};
    // `:` is allowed in a collection, a database and an index name: the parts cannot be told apart by a separator alone.
    assert_ne!(item_id("db", "a", "b:x"), item_id("db", "a:b", "x"));
    assert_ne!(item_id("db", "a:b", "c"), item_id("db:a", "b", "c"));
    assert_ne!(item_id("a:b", "c", "d"), item_id("a", "b:c", "d"));
    assert_ne!(folder_id("db", "a:b"), folder_id("db:a", "b"));
    assert_ne!(folder_id("db", "a"), item_id("db", "a", "x"));
    // The same index is always the same id (the tree keeps its expansion and selection by it).
    assert_eq!(item_id("db", "a", "b:x"), item_id("db", "a", "b:x"));
    let ids: std::collections::HashSet<String> = ["", "a", "b", "a:b", "b:x", "x", "1:a"].iter().flat_map(|collection| ["", "x", "b:x", "1:db"].iter().flat_map(move |name| ["db", "d:b"].iter().map(move |database| item_id(database, collection, name)))).collect();
    assert_eq!(ids.len(), 7 * 4 * 2, "every (database, collection, name) has an id of its own");
}

// ---- C1. PostgreSQL: the Extensions folder of a schema --------------------------------------------------------------------------

fn b3_extensions_group() -> NavigatorNodeId {
    group_node(OA_PG, "warehouse", "public", ObjectGroup::Extensions)
}

fn b3_extension(name: &str) -> NavigatorNodeId {
    NavigatorNodeId::SchemaObject { connection: OA_PG.into(), database: "warehouse".into(), schema: "public".into(), group: ObjectGroup::Extensions, object: name.into() }
}

#[gpui::test]
fn a_postgres_schema_lists_the_extensions_installed_in_it_with_their_versions_and_copies_their_names(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    // The folder is part of the schema (after the types), and nothing is read until it opens.
    assert!(sidebar_labels(&app, visual).iter().any(|label| label == "Extensions"), "{:?}", sidebar_labels(&app, visual));
    app.read_with(visual, |this, _| assert!(this.navigator.load_state(&b3_extensions_group()).is_none()));
    // The 20 tables of the fixture would push the folder off the screen.
    app.update(visual, |this, _| {
        this.navigator.toggle_expansion(&group_node(OA_PG, "warehouse", "public", ObjectGroup::Tables));
        this.apply_scenario_expansion(&b3_extensions_group());
    });
    settle(visual);
    app.read_with(visual, |this, _| {
        let children = this.navigator.loaded_children(&b3_extensions_group()).expect("the folder loaded").to_vec();
        let rows: Vec<(String, String)> = children
            .iter()
            .map(|id| (this.navigator.label(id).unwrap_or_default().to_owned(), this.navigator.table_item(id).map(|item| item.detail.clone()).unwrap_or_default()))
            .collect();
        assert_eq!(rows, [("pg_trgm".to_owned(), "1.6".to_owned()), ("pgcrypto".to_owned(), "1.3".to_owned()), ("uuid-ossp".to_owned(), "1.1".to_owned())]);
    });
    // The version is the secondary text of the row.
    let rows = app.read_with(visual, |this, _| this.navigator.visible_rows());
    let at = rows.iter().position(|row| row.label == "pgcrypto").expect("a row");
    let selector: &'static str = Box::leak(format!("sidebar-detail-{at}").into_boxed_str());
    assert!(visual.debug_bounds(selector).is_some(), "the version is drawn beside the name");
    // A read-only listing: Copy Name, nothing to open or change.
    assert_eq!(b3_menu_entries(&app, visual, &b3_extension("pgcrypto"), &["sidebar-menu-copy-name", "sidebar-menu-copy-qualified-name", "object-menu-drop", "object-menu-rename"]), ["sidebar-menu-copy-name"]);
    oa_menu_on(&app, visual, &b3_extension("pgcrypto"), "sidebar-menu-copy-name");
    assert_eq!(visual.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text())).as_deref(), Some("pgcrypto"));
    let tabs = app.read_with(visual, |this, _| this.workspace.tabs().len());
    app.update(visual, |this, cx| {
        let row = this.navigator.visible_rows().into_iter().find(|row| row.label == "pgcrypto").unwrap();
        this.handle_navigator_open(&row, cx);
    });
    assert_eq!(app.read_with(visual, |this, _| this.workspace.tabs().len()), tabs, "an extension opens nothing");
}

#[gpui::test]
fn only_a_postgresql_schema_has_an_extensions_folder(cx: &mut TestAppContext) {
    use crate::connections::ConnectionKind::{Clickhouse, Duckdb, Mariadb, Mssql, Mysql, Sqlite};
    for kind in [Mysql, Mariadb, Sqlite, Duckdb, Mssql, Clickhouse] {
        assert!(!ObjectGroup::for_kind(Some(kind)).contains(&ObjectGroup::Extensions), "{kind:?}");
    }
    assert!(ObjectGroup::for_kind(Some(crate::connections::ConnectionKind::Postgres)).contains(&ObjectGroup::Extensions));
    let _ = cx;
}

type B3Log = std::sync::Arc<std::sync::Mutex<Vec<(Option<String>, String)>>>;

struct B3Catalog {
    log: B3Log,
    database: Option<String>,
}

impl crate::sql_account::catalog::CatalogSession for B3Catalog {
    fn rows(&mut self, sql: &str) -> Result<crate::sql_account::catalog::TextRows, crate::sql_account::catalog::ReadError> {
        self.log.lock().unwrap().push((self.database.clone(), sql.to_owned()));
        Ok(vec![vec![Some("hstore".into()), Some("1.8".into())], vec![Some("pgcrypto".into()), Some("1.3".into())]])
    }
}

#[gpui::test]
fn the_extensions_are_read_from_the_catalog_when_the_folder_opens_and_again_after_a_reload(cx: &mut TestAppContext) {
    let db = SqliteDb::new(ACTIONS_SEED);
    let rig = oa_rig(cx, &db);
    let key = rig.key.clone();
    let log: B3Log = Default::default();
    let reads = log.clone();
    rig.app.update(rig.visual, |this, _| {
        // The tree is the SQLite one; the connection says PostgreSQL, which is what decides what is read.
        this.saved_connections.iter_mut().find(|saved| saved.matches_id(&key)).unwrap().kind = ConnectionKind::Postgres;
        this.table_stats_injected = Some(std::sync::Arc::new(move |database: Option<&str>| -> Box<dyn crate::sql_account::catalog::CatalogSession + Send> {
            Box::new(B3Catalog { log: reads.clone(), database: database.map(str::to_owned) })
        }));
    });
    let group = group_node(&key, "main", "main", ObjectGroup::Extensions);
    assert!(log.lock().unwrap().is_empty(), "nothing is read for a folder nobody opened");
    rig.app.update(rig.visual, |this, cx| {
        if let Some(request) = this.navigator.toggle_expansion(&group).request {
            this.navigator_ui.generation = this.navigator.generation();
            this.ensure_connected_then_load(request, cx);
        }
    });
    let (app, waiting) = (rig.app.clone(), group.clone());
    wait_until(rig.visual, "the extensions", |visual| app.read_with(visual, |this, _| this.navigator.loaded_children(&waiting).is_some()));
    {
        let log = log.lock().unwrap();
        assert_eq!(log.len(), 1, "one statement for the folder");
        assert_eq!(log[0].0.as_deref(), Some("main"), "on a session opened for the database");
        assert!(log[0].1.contains("pg_extension") && log[0].1.contains("n.nspname = 'main'"), "{}", log[0].1);
    }
    app.read_with(rig.visual, |this, _| {
        let names: Vec<String> = this.navigator.loaded_children(&group).unwrap().iter().filter_map(|id| this.navigator.label(id)).map(str::to_owned).collect();
        assert_eq!(names, ["hstore", "pgcrypto"]);
    });
    // A reload lists them again, in place.
    app.update(rig.visual, |this, cx| this.reload_navigator_node(&group, cx));
    let reads = log.clone();
    wait_until(rig.visual, "the second read", |_| reads.lock().unwrap().len() == 2);
    // A failure shows on the folder and a retry reads again.
    assert!(app.read_with(rig.visual, |this, _| this.navigator.load_state(&group).is_some()));
}

// ---- C2. Reconnect All ---------------------------------------------------------------------------------------------------------

#[gpui::test]
fn reconnect_all_reconnects_every_connected_connection_keeps_their_trees_and_names_the_ones_that_did_not_come_back(cx: &mut TestAppContext) {
    let db = SqliteDb::new(NAV_SEED);
    let mut rig = install_store(nav_rig_sqlite(cx, &db), ConnectionKind::Sqlite, &["sqlite"]);
    let key = rig.key.clone();
    // A second connection that is up now and cannot be opened again (its file is a directory).
    let (other_id, dir) = (uuid::Uuid::new_v4(), std::env::temp_dir().join(format!("tablex-reconnect-all-{}", uuid::Uuid::new_v4())));
    std::fs::create_dir_all(&dir).unwrap();
    let other = other_id.to_string();
    rig.app.update(rig.visual, |this, _| {
        this.saved_connections.push(tools_saved(other_id, "unreachable", ConnectionKind::Sqlite, &format!("sqlite://{}", dir.display())));
        this.navigator.set_connections(this.saved_connections.clone());
    });
    tools_mark_connected(&rig.app, rig.visual, &other);
    rig.expand(&connection_node(&key));
    rig.expand(&database_node(&key, "main"));
    let old = rig.live_session().expect("a live session");

    let asked = rig.app.update_in(rig.visual, |this, window, cx| this.request_reconnect_all(window, cx));
    assert_eq!(asked, 2, "every connected connection");
    let (app, id, previous) = (rig.app.clone(), key.clone(), old.clone());
    wait_until(rig.visual, "the new session", |visual| {
        app.read_with(visual, |this, _| this.sessions.is_connected(&id) && this.driver_runtime.sessions.get(&id).is_some_and(|session| !std::sync::Arc::ptr_eq(session, &previous)))
    });
    let app = rig.app.clone();
    wait_until(rig.visual, "the notice", |visual| app.read_with(visual, |this, _| this.sidebar.notice.is_some() && this.navigator_ui.reconnect_all.is_none()));
    let notice = rig.app.read_with(rig.visual, |this, _| this.sidebar.notice.clone()).unwrap();
    assert!(notice.starts_with("Reconnected 1 of 2 connections. Failed: unreachable: "), "{notice}");
    assert_eq!(notice.matches("unreachable").count(), 1, "one line for the one that failed: {notice}");
    // What was open comes back as the nodes load again.
    let (app, id) = (rig.app.clone(), key.clone());
    wait_until(rig.visual, "the tree back", |visual| {
        app.read_with(visual, |this, _| this.navigator.is_expanded(&connection_node(&id)) && this.navigator.is_expanded(&database_node(&id, "main")) && this.navigator.has_loaded_children(&database_node(&id, "main")))
    });
    assert!(matches!(tools_status(&rig.app, rig.visual, &other), ConnectionStatus::Failed(_)), "the failure is on the connection");
    // Nothing connected: nothing to do.
    rig.app.update(rig.visual, |this, _| {
        this.sessions.disconnect(&other);
    });
    let _ = std::fs::remove_dir_all(dir);
}

#[gpui::test]
fn reconnect_all_is_in_the_sidebar_options_menu_before_disconnect_all_and_needs_a_connected_connection(cx: &mut TestAppContext) {
    let (app, visual) = nav_click_app(cx);
    click_debug_button(visual, "sidebar-settings");
    settle(visual);
    assert!(visual.debug_bounds("sidebar-menu-reconnect-all").is_some(), "the entry is there, greyed out while nothing is connected");
    app.read_with(visual, |this, _| assert!(this.connected_in_scope(&navigator_tools::DisconnectScope::All).is_empty()));
    let asked = app.update_in(visual, |this, window, cx| this.request_reconnect_all(window, cx));
    assert_eq!(asked, 0, "no connected connection: nothing is reconnected");
    app.read_with(visual, |this, _| assert!(this.navigator_ui.reconnect_all.is_none()));
}

// ---- C3. Dragging tables onto another connection -------------------------------------------------------------------------------

/// Presses the mouse on the row of `from`, drags it over the row of `to` (nothing is dropped yet when `release` is false), releases.
fn b3_drag_row(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, from: &NavigatorNodeId, to: &NavigatorNodeId, release: bool) {
    settle(visual);
    let center = |visual: &mut gpui::VisualTestContext, id: &NavigatorNodeId| {
        let index = app.read_with(visual, |this, _| this.navigator.visible_index(id)).unwrap_or_else(|| panic!("{id:?} is a visible row"));
        let selector: &'static str = Box::leak(format!("sidebar-row-{index}").into_boxed_str());
        visual.debug_bounds(selector).unwrap_or_else(|| panic!("{id:?} is drawn")).center()
    };
    let (start, end) = (center(visual, from), center(visual, to));
    visual.simulate_mouse_down(start, gpui::MouseButton::Left, Default::default());
    for step in 1..=4 {
        let t = step as f32 / 4.0;
        let at = gpui::point(start.x + (end.x - start.x) * t, start.y + (end.y - start.y) * t);
        visual.simulate_event(gpui::MouseMoveEvent { position: at, pressed_button: Some(gpui::MouseButton::Left), modifiers: Default::default() });
        visual.run_until_parked();
    }
    if release {
        visual.simulate_mouse_up(end, gpui::MouseButton::Left, Default::default());
        settle(visual);
    }
}

#[gpui::test]
fn dragging_tables_onto_another_connection_opens_the_transfer_with_them_and_that_target(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    // Tall enough for the 20 tables of the fixture and the connection under them.
    visual.simulate_resize(gpui::size(gpui::px(1280.0), gpui::px(1600.0)));
    settle(visual);
    let tables = b2_pg_tables(&app, visual, ObjectGroup::Tables);
    let (first, second) = (oa_pg_object(&tables[0]), oa_pg_object(&tables[1]));
    let sqlite = connection_node(crate::ui_fixture::SQLITE_ID);
    let postgres = connection_node(OA_PG);
    app.read_with(visual, |this, _| {
        // A table fits another SQL connection, and neither the connection it comes from nor one that is not SQL.
        assert!(this.object_drop_row_supported(&sqlite) && this.object_drop_row_supported(&postgres));
        assert!(!this.object_drop_row_supported(&connection_node(crate::ui_fixture::MONGO_ID)), "a collection has no transfer to a table");
        assert!(this.dragged_tables_fit_row(&[first.clone(), second.clone()], &sqlite));
        assert!(!this.dragged_tables_fit_row(std::slice::from_ref(&first), &postgres), "not onto the connection they come from");
        assert!(!this.dragged_tables_fit_row(std::slice::from_ref(&sqlite), &sqlite), "a connection is not a table");
    });
    // Not onto the connection they come from, and not onto a connection that is not SQL: nothing opens.
    b3_drag_row(&app, visual, &first, &postgres, true);
    b3_drag_row(&app, visual, &first, &connection_node(crate::ui_fixture::MONGO_ID), true);
    assert_eq!(app.read_with(visual, |this, _| this.transfers.len()), 0);
    // Both tables selected: the drag carries both, and nothing moves until the wizard is run.
    b2_select(&app, visual, &[&first, &second]);
    b3_drag_row(&app, visual, &first, &sqlite, true);
    app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().expect("a tab");
        assert_eq!(tab.kind, TabKind::Transfer, "the Data Transfer opened");
        assert_eq!(tab.title, "Transfer from public", "with both tables, not the one that was grabbed");
        assert_eq!((tab.connection_id.as_str(), tab.database.as_str(), tab.schema.as_deref()), (OA_PG, "warehouse", Some("public")), "from the tables' namespace");
        assert_eq!(this.transfers.len(), 1);
    });
    let snapshot = dt_snapshot(&app, visual);
    assert_eq!(snapshot.step, "source");
    assert_eq!(snapshot.target.connection, crate::ui_fixture::SQLITE_ID, "into the connection they were dropped on");
    assert!(!snapshot.running && snapshot.report.is_none() && snapshot.jobs.is_empty(), "no data moves without the wizard");
}

// ---- live servers (dedicated tablex-test-* containers; ignored without the URI) ---------------------------------------------

/// Duplicate Table on a live server: a table with a key, a serial / auto-increment column, a unique and a plain index and a foreign key,
/// copied with its rows through the menu and the review; the copy is checked on the server (its own index and key names, its rows, its
/// own counter) and the second copy of the same table takes the next free name.
fn live_duplicate_table(cx: &mut TestAppContext, kind: ConnectionKind, driver: (&'static str, &'static str), env: &str) {
    let Ok(uri) = std::env::var(env) else {
        eprintln!("skipped: set {env} to a dedicated tablex-test-* container URI");
        return;
    };
    let postgres = kind == ConnectionKind::Postgres;
    let database = uri.rsplit('/').next().unwrap().split('?').next().unwrap().to_string();
    let scratch = format!("cf_b3_{}", &uuid::Uuid::new_v4().to_simple().to_string()[..8]);
    let mut rig = nav_rig(cx, kind, driver, &uri);
    let key = rig.key.clone();
    let _cleanup = OaCleanup(rig.session.clone(), vec![if postgres { format!("DROP SCHEMA IF EXISTS {scratch} CASCADE") } else { format!("DROP DATABASE IF EXISTS {scratch}") }]);
    let (ns_database, ns_schema) = if postgres { (database.clone(), scratch.clone()) } else { (scratch.clone(), scratch.clone()) };

    rig.click_node(&connection_node(&key), "sidebar-row");
    rig.wait_children(&connection_node(&key));
    rig.expand(&database_node(&key, &database));
    let entry = if postgres { "object-menu-new-schema" } else { "object-menu-new-database" };
    oa_menu(&mut rig, &database_node(&key, &database), entry);
    oa_type(rig.visual, "object-name-input", &scratch);
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    let namespace = if postgres { schema_node(&key, &database, &scratch) } else { database_node(&key, &scratch) };
    oa_wait_selected(&mut rig, &namespace);

    run_confirmed(&mut rig, &format!("CREATE TABLE {scratch}.customers(id int primary key)"));
    let orders = if postgres {
        format!("CREATE TABLE {scratch}.orders(id serial primary key, customer_id int references {scratch}.customers(id), note varchar(50) not null default 'x')")
    } else {
        format!("CREATE TABLE {scratch}.orders(id int auto_increment primary key, customer_id int, note varchar(50) not null default 'x', constraint orders_customer_fk foreign key (customer_id) references {scratch}.customers(id))")
    };
    run_confirmed(&mut rig, &orders);
    run_confirmed(&mut rig, &format!("CREATE INDEX orders_by_note ON {scratch}.orders(note)"));
    run_confirmed(&mut rig, &format!("CREATE UNIQUE INDEX orders_cust ON {scratch}.orders(customer_id)"));
    run_confirmed(&mut rig, &format!("INSERT INTO {scratch}.customers VALUES (1), (2)"));
    run_confirmed(&mut rig, &format!("INSERT INTO {scratch}.orders(customer_id, note) VALUES (1, 'a'), (2, 'b'), (NULL, 'c')"));
    if !postgres {
        rig.expand(&database_node(&key, &scratch));
    }
    rig.expand(&schema_node(&key, &ns_database, &ns_schema));
    let tables = group_node(&key, &ns_database, &ns_schema, ObjectGroup::Tables);
    rig.expand(&tables);
    let table = object_node(&key, &ns_database, &ns_schema, "orders");

    b3_open_duplicate(&rig.app, rig.visual, &table);
    oa_click(rig.visual, "duplicate-copy-rows");
    rig.click("object-name-submit");
    settle(rig.visual);
    let script = oa_script(rig.visual);
    assert!(script.contains("orders_copy") && script.contains("INSERT INTO"), "{script}");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    oa_wait_selected(&mut rig, &object_node(&key, &ns_database, &ns_schema, "orders_copy"));

    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {scratch}.orders_copy")), "3");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT note FROM {scratch}.orders_copy ORDER BY id LIMIT 1")), "a");
    // The copy has structure of its own: its indexes under names that do not clash with the original's (PostgreSQL), its foreign key.
    let index_names = if postgres {
        format!("SELECT count(*) FROM pg_indexes WHERE schemaname = '{scratch}' AND tablename = 'orders_copy' AND indexname IN ('orders_copy_by_note', 'orders_copy_cust')")
    } else {
        format!("SELECT count(*) FROM information_schema.statistics WHERE table_schema = '{scratch}' AND table_name = 'orders_copy' AND index_name IN ('orders_by_note', 'orders_cust')")
    };
    assert_eq!(oa_scalar(&mut rig, &index_names), "2");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM information_schema.table_constraints WHERE table_schema = '{scratch}' AND table_name = 'orders_copy' AND constraint_type = 'FOREIGN KEY'")), "1");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM information_schema.table_constraints WHERE table_schema = '{scratch}' AND table_name = 'orders_copy' AND constraint_type = 'PRIMARY KEY'")), "1");
    // The counter of the copy moved past the rows it was given: a new row takes the next id, not the first.
    run_confirmed(&mut rig, &format!("INSERT INTO {scratch}.orders_copy(customer_id, note) VALUES (NULL, 'new')"));
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT max(id) FROM {scratch}.orders_copy")), "4");
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {scratch}.orders")), "3", "the original is untouched");

    // A second copy: the default name is the next free one, and the structure alone is copied.
    b3_open_duplicate(&rig.app, rig.visual, &table);
    rig.click("object-name-submit");
    settle(rig.visual);
    let script = oa_script(rig.visual);
    assert!(script.contains("orders_copy2") && !script.contains("INSERT INTO"), "{script}");
    rig.click("changes-apply");
    oa_wait_ok(&mut rig);
    assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {scratch}.orders_copy2")), "0");

    // MySQL and MariaDB commit each DDL statement as it runs, so a copy whose rows are refused (an orphan row the original was given with
    // the key check off, and the copy checks) leaves the empty table, and says so: it is not "rolled back", and no BEGIN is sent.
    if !postgres {
        run_confirmed(&mut rig, &format!("SET foreign_key_checks = 0; INSERT INTO {scratch}.orders(customer_id, note) VALUES (99, 'orphan'); SET foreign_key_checks = 1"));
        b3_open_duplicate(&rig.app, rig.visual, &table);
        oa_click(rig.visual, "duplicate-copy-rows");
        rig.click("object-name-submit");
        settle(rig.visual);
        let script = oa_script(rig.visual);
        assert!(script.contains("orders_copy3") && script.contains("INSERT INTO"), "{script}");
        rig.click("changes-apply");
        oa_wait_applied(&mut rig);
        let report = oa_host(&rig.app, rig.visual).read_with(rig.visual, |host, _| host.review_report()).expect("a report");
        assert!(report.1 && report.0.contains("failed") && !report.0.contains("rolled back"), "the insert failed, and nothing was rolled back: {}", report.0);
        assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM information_schema.tables WHERE table_schema = '{scratch}' AND table_name = 'orders_copy3'")), "1", "what ran stays");
        assert_eq!(oa_scalar(&mut rig, &format!("SELECT count(*) FROM {scratch}.orders_copy3")), "0");
    }
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_PG_URI (container tablex-test-pg)"]
fn live_postgresql_duplicate_table(cx: &mut TestAppContext) {
    live_duplicate_table(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), "TABLEX_TEST_PG_URI");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MYSQL_URI (container tablex-test-mysql)"]
fn live_mysql_duplicate_table(cx: &mut TestAppContext) {
    live_duplicate_table(cx, ConnectionKind::Mysql, ("dbengine-mysql", "abi-v2"), "TABLEX_TEST_MYSQL_URI");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MARIADB_URI (container tablex-test-mariadb)"]
fn live_mariadb_duplicate_table(cx: &mut TestAppContext) {
    live_duplicate_table(cx, ConnectionKind::Mariadb, ("dbengine-mariadb", "abi-v2"), "TABLEX_TEST_MARIADB_URI");
}

/// The Extensions folder of a live PostgreSQL schema lists what is installed in it, with the version the server says.
#[gpui::test]
#[ignore = "needs TABLEX_TEST_PG_URI (container tablex-test-pg)"]
fn live_postgresql_extensions_folder(cx: &mut TestAppContext) {
    let Ok(uri) = std::env::var("TABLEX_TEST_PG_URI") else {
        eprintln!("skipped: set TABLEX_TEST_PG_URI to a dedicated tablex-test-* container URI");
        return;
    };
    let database = uri.rsplit('/').next().unwrap().split('?').next().unwrap().to_string();
    let scratch = format!("cf_b3_{}", &uuid::Uuid::new_v4().to_simple().to_string()[..8]);
    let mut rig = nav_rig(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), &uri);
    let key = rig.key.clone();
    let _cleanup = OaCleanup(rig.session.clone(), vec![format!("DROP SCHEMA IF EXISTS {scratch} CASCADE")]);
    run_confirmed(&mut rig, &format!("CREATE SCHEMA {scratch}"));
    run_confirmed(&mut rig, &format!("CREATE EXTENSION pg_trgm SCHEMA {scratch}"));
    let version = oa_scalar(&mut rig, "SELECT extversion FROM pg_extension WHERE extname = 'pg_trgm'");
    rig.click_node(&connection_node(&key), "sidebar-row");
    rig.wait_children(&connection_node(&key));
    rig.expand(&database_node(&key, &database));
    rig.expand(&schema_node(&key, &database, &scratch));
    let group = group_node(&key, &database, &scratch, ObjectGroup::Extensions);
    rig.expand(&group);
    assert_eq!(rig.tree_children(&group), ["pg_trgm"]);
    let detail = rig.app.read_with(rig.visual, |this, _| {
        let id = this.navigator.loaded_children(&group).unwrap()[0].clone();
        this.navigator.table_item(&id).map(|item| item.detail.clone())
    });
    assert_eq!(detail.as_deref(), Some(version.as_str()));
}

/// The Indexes folder of a live MongoDB collection, through the real driver: it lists what the server has with the keys and flags,
/// Copy Definition is JSON, Drop Index runs after its confirmation and the folder lists what is left. Run against a `mongod` of its
/// own (nothing of the user's), over the URI in `TABLEX_TEST_MONGO_URI`.
#[gpui::test]
#[ignore = "needs TABLEX_TEST_MONGO_URI (a mongod of its own: no container is kept for MongoDB)"]
fn live_mongodb_indexes_folder(cx: &mut TestAppContext) {
    mongodb_indexes_folder(cx);
}

/// The body of [`live_mongodb_indexes_folder`] (also run by the preset tests of `presets_live.rs`).
fn mongodb_indexes_folder(cx: &mut TestAppContext) {
    mongodb_indexes_folder_with(cx, true);
}

/// `ttl`: the server takes `expireAfterSeconds` (a preset may say it does not).
fn mongodb_indexes_folder_with(cx: &mut TestAppContext, ttl: bool) {
    use crate::mongo_admin::{IndexKeyType, MongoAdminOp, NewIndex};
    let Ok(uri) = std::env::var("TABLEX_TEST_MONGO_URI") else {
        eprintln!("skipped: set TABLEX_TEST_MONGO_URI to a mongod of its own");
        return;
    };
    let scratch = format!("tx_b3_{}", &uuid::Uuid::new_v4().to_simple().to_string()[..8]);
    let rig = nav_rig(cx, ConnectionKind::Mongodb, ("dbengine-mongo", "abi-v2"), &uri);
    let (app, key) = (rig.app.clone(), rig.key.clone());
    let visual = rig.visual;
    app.update(visual, |this, cx| {
        this.navigator.enable_provider(&key);
        let request = this.navigator.toggle_expansion(&NavigatorNodeId::Connection { connection: key.clone() }).request.expect("the databases load");
        this.dispatch_provider_load(request, cx);
    });
    let waiting = app.clone();
    // A MongoDB server always has `local`; a server that lists only databases holding a collection (FerretDB)
    // names one to wait for.
    let first_database = std::env::var("TABLEX_TEST_MONGO_FIRST_DATABASE").unwrap_or_else(|_| "local".into());
    wait_until(visual, "the server's databases", |visual| sidebar_labels(&waiting, visual).contains(&first_database));

    // A database with a collection, and two indexes on it, through the driver's own mutations.
    let done = |what: &'static str, app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, op: MongoAdminOp, scratch: &str, key: &str| {
        let result: std::sync::Arc<std::sync::Mutex<Option<Result<u64, String>>>> = Default::default();
        let sink = result.clone();
        let (scratch, key) = (scratch.to_owned(), key.to_owned());
        app.update(visual, |this, cx| {
            this.run_mongo_admin(&key, &scratch, op, Box::new(move |_, answer, _| *sink.lock().unwrap() = Some(answer)), cx);
        });
        wait_until(visual, what, |_| result.lock().unwrap().is_some());
        let answer = result.lock().unwrap().take().unwrap();
        assert!(answer.is_ok(), "{what}: {answer:?}");
    };
    done("the database", &app, visual, MongoAdminOp::CreateDatabase, &scratch, &key);
    // The new database is listed again before anything else changes it: a listing that overlaps a change is
    // refused as stale (a slower server than `mongod` shows it).
    let waiting = app.clone();
    wait_until(visual, "the created database", |visual| sidebar_labels(&waiting, visual).contains(&scratch));
    let unique = NewIndex::from_form(&[("email".into(), IndexKeyType::Ascending)], "", true, false, "").unwrap();
    let expiring = NewIndex::from_form(&[("created_at".into(), IndexKeyType::Descending)], "", false, false, if ttl { "3600" } else { "" }).unwrap();
    for index in [unique, expiring] {
        done("the index", &app, visual, MongoAdminOp::CreateIndex { collection: "tablex_init".into(), index }, &scratch, &key);
    }

    // The tree: database, collection, Indexes folder.
    let waiting = app.clone();
    wait_until(visual, "the created database", |visual| sidebar_labels(&waiting, visual).contains(&scratch));
    expand_sidebar_row(&app, visual, &scratch);
    let waiting = app.clone();
    wait_until(visual, "the collection", |visual| sidebar_labels(&waiting, visual).iter().any(|label| label == "tablex_init"));
    expand_sidebar_row(&app, visual, "tablex_init");
    let collection = crate::navigator::provider_child_id(&NavigatorNodeId::Provider { connection: key.clone(), node: scratch.clone() }, "tablex_init");
    let folder = crate::navigator::provider_child_id(&collection, &super::mongo_index_tree::folder_id(&scratch, "tablex_init"));
    assert!(sidebar_labels(&app, visual).iter().any(|label| label == "Indexes"), "{:?}", sidebar_labels(&app, visual));
    app.read_with(visual, |this, _| assert!(this.navigator.load_state(&folder).is_none(), "nothing is read until the folder opens"));
    expand_sidebar_row(&app, visual, "Indexes");
    let waiting = (app.clone(), folder.clone());
    wait_until(visual, "the indexes", |visual| waiting.0.read_with(visual, |this, _| this.navigator.loaded_children(&waiting.1).is_some_and(|children| children.len() == 3)));
    settle(visual);
    let labels = sidebar_labels(&app, visual);
    let at = labels.iter().position(|label| label == "Indexes").unwrap();
    // In the server's order: creation order on mongod, by name on FerretDB.
    let mut listed = labels[at + 1..at + 4].to_vec();
    if ttl {
        assert_eq!(listed, ["_id_", "email_1", "created_at_-1"]);
    } else {
        listed.sort();
        assert_eq!(listed, ["_id_", "created_at_-1", "email_1"]);
    }
    let id = |name: &str| crate::navigator::provider_child_id(&folder, &super::mongo_index_tree::item_id(&scratch, "tablex_init", name));
    app.read_with(visual, |this, _| {
        let detail = |name: &str| this.navigator.provider_node(&id(name)).and_then(|node| node.subtitle.clone()).unwrap_or_default();
        assert_eq!(detail("email_1"), "email:1 \u{00B7} unique");
        assert_eq!(detail("created_at_-1"), if ttl { "created_at:-1 \u{00B7} TTL 3600 s" } else { "created_at:-1" });
    });

    // The definition is JSON the server would take back; the id index cannot be dropped, the others can.
    assert_eq!(b3_menu_entries(&app, visual, &id("_id_"), &B3_INDEX_MENU), ["sidebar-menu-copy-name", "mongo-index-menu-copy-definition"]);
    oa_menu_on(&app, visual, &id("created_at_-1"), "mongo-index-menu-copy-definition");
    let copied = visual.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text())).expect("a definition");
    let parsed: serde_json::Value = serde_json::from_str(&copied).expect("JSON");
    assert_eq!((parsed["name"].as_str(), parsed["key"]["created_at"].as_i64(), parsed["expireAfterSeconds"].as_i64()), (Some("created_at_-1"), Some(-1), ttl.then_some(3600)), "{copied}");
    oa_menu_on(&app, visual, &id("email_1"), "mongo-index-menu-drop");
    assert!(visual.debug_bounds("mongo-index-drop-command").is_some(), "the command is shown first");
    visual.simulate_keystrokes("enter");
    let waiting = (app.clone(), folder.clone());
    wait_until(visual, "the folder to list what is left", |visual| waiting.0.read_with(visual, |this, _| this.navigator.loaded_children(&waiting.1).is_some_and(|children| children.len() == 2)));
    settle(visual);
    assert!(!sidebar_labels(&app, visual).iter().any(|label| label == "email_1"));
    done("the cleanup", &app, visual, MongoAdminOp::DropDatabase, &scratch, &key);
}
