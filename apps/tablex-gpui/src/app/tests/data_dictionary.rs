// Export Data Dictionary: the real dialog, opened from the real navigator menus (SQL schema, MongoDB database) and the palette, over a
// scripted reader (a fake session that lists the tables, describes them from a state the tests change, and logs every call). The filter,
// the checkboxes, the format Select, Export and the native save panel, Cancel and the write error are driven with real clicks and keys;
// what the file says is read back from the path the test chose.

use crate::app::command_palette::StaticAction;
use crate::app::data_dictionary::{InjectedMongo, MongoSource, Snapshot};
use crate::app::schema_compare::{InjectedReader, SchemaReader};
use crate::mongo_admin::MongoIndexInfo;
use crate::mongo_sample::{Sample, SampledField};
use engine_driver_api::sql::{TableColumn, TableForeignKey, TableProperties};

#[derive(Default)]
struct DdServer {
    /// `(name, is_view, description)`.
    objects: Vec<(String, bool, TableProperties)>,
    opened: usize,
    closed: usize,
    described: Vec<String>,
    fail_on: Option<String>,
    /// A description waits here until it is cleared (or the run is cancelled and the reader dropped).
    hold: bool,
    bulk: bool,
    /// Names in `objects` that are materialized views.
    matviews: Vec<String>,
}

type DdState = std::sync::Arc<std::sync::Mutex<DdServer>>;

struct DdReader(DdState);

impl SchemaReader for DdReader {
    fn list(&mut self) -> Result<Vec<(String, bool)>, String> {
        Ok(self.0.lock().unwrap().objects.iter().map(|(name, view, _)| (name.clone(), *view)).collect())
    }

    fn list_all(&mut self) -> Result<Vec<(String, crate::data_dictionary::ObjectKind)>, String> {
        use crate::data_dictionary::ObjectKind;
        let state = self.0.lock().unwrap();
        Ok(state
            .objects
            .iter()
            .map(|(name, view, _)| (name.clone(), if state.matviews.contains(name) { ObjectKind::MaterializedView } else if *view { ObjectKind::View } else { ObjectKind::Table }))
            .collect())
    }

    fn describe_all(&mut self, page: &mut dyn FnMut(Vec<(String, TableProperties)>) -> bool) -> Result<(), String> {
        let (objects, bulk) = {
            let state = self.0.lock().unwrap();
            (state.objects.clone(), state.bulk)
        };
        if bulk {
            for chunk in objects.chunks(3) {
                if !page(chunk.iter().map(|(name, _, properties)| (name.clone(), properties.clone())).collect()) {
                    break;
                }
            }
        }
        Ok(())
    }

    fn describe(&mut self, name: &str) -> Result<Option<TableProperties>, String> {
        loop {
            let mut state = self.0.lock().unwrap();
            if state.hold {
                drop(state);
                std::thread::sleep(std::time::Duration::from_millis(5));
                continue;
            }
            state.described.push(name.to_owned());
            if state.fail_on.as_deref() == Some(name) {
                return Err(format!("permission denied for table {name}"));
            }
            return Ok(state.objects.iter().find(|(candidate, ..)| candidate == name).map(|(.., properties)| properties.clone()));
        }
    }
}

impl Drop for DdReader {
    fn drop(&mut self) {
        self.0.lock().unwrap().closed += 1;
    }
}

fn dd_column(name: &str, data_type: &str, primary_key: bool) -> TableColumn {
    TableColumn { name: name.into(), data_type: data_type.into(), nullable: !primary_key, primary_key, ..TableColumn::default() }
}

fn dd_table(columns: Vec<TableColumn>) -> TableProperties {
    TableProperties { columns, ..TableProperties::default() }
}

/// customers, orders (a foreign key to customers), a view over both, and `ledger` that cannot be described.
fn dd_server() -> DdState {
    let mut orders = dd_table(vec![dd_column("id", "integer", true), dd_column("customer_id", "integer", false), dd_column("note", "text", false)]);
    orders.columns[2].comment = Some("Free | text".into());
    orders.foreign_keys = Some(vec![TableForeignKey {
        name: "orders_customer_fk".into(),
        table: "orders".into(),
        columns: vec!["customer_id".into()],
        referenced_table: "customers".into(),
        referenced_columns: vec!["id".into()],
        on_update: None,
        on_delete: Some("CASCADE".into()),
        definition: None,
    }]);
    let mut view = dd_table(vec![dd_column("name", "text", false)]);
    view.ddl = Some("CREATE VIEW recent AS SELECT name FROM customers".into());
    let mut daily = dd_table(vec![dd_column("day", "date", false)]);
    daily.ddl = Some("SELECT day FROM customers".into());
    daily.indexes = Some(vec![engine_driver_api::sql::TableIndex { name: "daily_day_idx".into(), columns: vec!["day".into()], unique: true, primary: false, method: Some("btree".into()), definition: None }]);
    let server = DdServer {
        matviews: vec!["daily".into()],
        objects: vec![
            ("daily".into(), true, daily),
            ("customers".into(), false, dd_table(vec![dd_column("id", "integer", true), dd_column("name", "text", false)])),
            ("ledger".into(), false, dd_table(vec![dd_column("id", "integer", true)])),
            ("orders".into(), false, orders),
            ("recent".into(), true, view),
        ],
        ..DdServer::default()
    };
    std::sync::Arc::new(std::sync::Mutex::new(server))
}

fn dd_wire(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, server: &DdState) {
    let server = server.clone();
    app.update(visual, |this, _| {
        this.schema_compare_injected = Some(std::sync::Arc::new(move |_: &crate::app::data_transfer::Namespace| -> Box<dyn SchemaReader> {
            server.lock().unwrap().opened += 1;
            Box::new(DdReader(server.clone()))
        }) as std::sync::Arc<InjectedReader>);
    });
}

fn dd_schema() -> NavigatorNodeId {
    NavigatorNodeId::Schema { connection: OA_PG.into(), database: "warehouse".into(), schema: "public".into() }
}

struct DdRig<'a> {
    app: gpui::Entity<AppRoot>,
    visual: &'a mut gpui::VisualTestContext,
    server: DdState,
}

fn dd_rig(cx: &mut TestAppContext) -> DdRig<'_> {
    let (app, visual, _, _) = oa_pg(cx);
    let server = dd_server();
    dd_wire(&app, visual, &server);
    DdRig { app, visual, server }
}

fn dd_temp(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("tablex-dd-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

impl DdRig<'_> {
    fn snapshot(&mut self) -> Snapshot {
        let dialog = crate::app::data_dictionary::last_dialog().expect("a dialog was opened");
        dialog.read_with(self.visual, |dialog, cx| dialog.snapshot(cx))
    }

    fn click(&mut self, selector: &'static str) {
        oa_click(self.visual, selector);
    }

    fn open(&mut self) {
        oa_menu_on(&self.app, self.visual, &dd_schema(), "object-menu-data-dictionary");
        self.wait_listed();
    }

    fn wait_listed(&mut self) {
        let dialog = crate::app::data_dictionary::last_dialog().expect("a dialog was opened");
        wait_until(self.visual, "the objects to be listed", |visual| dialog.read_with(visual, |dialog, cx| !dialog.snapshot(cx).loading));
        settle(self.visual);
    }

    /// Export…, the panel answered with `path`.
    fn export_to(&mut self, path: &std::path::Path) {
        self.click("dd-export");
        assert!(self.visual.did_prompt_for_new_path(), "Export asks for a destination");
        let chosen = path.to_path_buf();
        self.visual.simulate_new_path_selection(move |_| Some(chosen.clone()));
        settle(self.visual);
    }

    fn wait_phase(&mut self, phase: &'static str) {
        let dialog = crate::app::data_dictionary::last_dialog().expect("a dialog was opened");
        wait_until(self.visual, "the phase", |visual| dialog.read_with(visual, |dialog, cx| dialog.snapshot(cx).phase.starts_with(phase)));
        settle(self.visual);
    }
}

#[gpui::test]
fn the_schema_menu_and_the_palette_open_the_dialog_that_lists_the_tables_and_views(cx: &mut TestAppContext) {
    let mut rig = dd_rig(cx);
    rig.open();
    for selector in ["dd-filter", "dd-all", "dd-none", "dd-count", "dd-list", "dd-format", "dd-include-indexes", "dd-include-fks", "dd-include-definitions", "dd-include-rows", "dd-export", "dd-cancel"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    let snapshot = rig.snapshot();
    assert_eq!(snapshot.names.iter().map(|(name, on)| (name.as_str(), *on)).collect::<Vec<_>>(), [("customers", true), ("daily", true), ("ledger", true), ("orders", true), ("recent", true)]);
    assert_eq!((snapshot.format, snapshot.include, snapshot.phase.as_str()), ("Markdown", (true, true, true, true), "Choosing"));
    // The names were read on a session of their own, which is let go of; nothing was described.
    let state = rig.server.lock().unwrap();
    assert_eq!((state.opened, state.closed, state.described.len()), (1, 1, 0));
    drop(state);
    // Offered on a schema, not on a table row.
    assert!(rig.app.read_with(rig.visual, |this, _| {
        this.object_menu_items(&dd_schema()).contains(&crate::app::object_actions::ObjectMenuItem::DataDictionary)
            && !this.object_menu_items(&oa_pg_object("orders")).contains(&crate::app::object_actions::ObjectMenuItem::DataDictionary)
    }));
    // The palette: the schema selected in the navigator.
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("dd-export").is_none(), "Escape closes the dialog");
    rig.app.update(rig.visual, |this, _| this.navigator.select(dd_schema()));
    rig.visual.update(|window, cx| rig.app.update(cx, |this, cx| StaticAction::DataDictionary.run(this, window, cx)));
    rig.wait_listed();
    assert!(rig.visual.debug_bounds("dd-export").is_some());
    assert_eq!(rig.snapshot().names.len(), 5);
}

#[gpui::test]
fn the_filter_the_checkboxes_and_export_write_a_markdown_file_of_the_chosen_objects(cx: &mut TestAppContext) {
    let mut rig = dd_rig(cx);
    rig.open();
    // None unchecks every object and Export has nothing to do (no save panel opens).
    rig.click("dd-none");
    assert!(rig.snapshot().names.iter().all(|(_, on)| !on));
    rig.click("dd-export");
    assert!(!rig.visual.did_prompt_for_new_path(), "Export is disabled without an object");
    // The filter narrows the list; All checks what it shows only.
    rig.click("dd-filter");
    rig.visual.simulate_input("ord");
    settle(rig.visual);
    assert_eq!(rig.snapshot().shown, 1);
    rig.click("dd-all");
    assert_eq!(rig.snapshot().names.iter().filter(|(_, on)| *on).map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["orders"]);
    // A real click on a row's checkbox: the second row of the full list is `ledger` once the filter is cleared.
    rig.visual.simulate_keystrokes("backspace backspace backspace");
    settle(rig.visual);
    assert_eq!(rig.snapshot().shown, 5);
    rig.click("dd-item-4");
    rig.click("dd-include-fks");
    let snapshot = rig.snapshot();
    assert_eq!((snapshot.names.iter().filter(|(_, on)| *on).count(), snapshot.include), (2, (true, false, true, true)));
    let path = dd_temp("dictionary.md");
    rig.export_to(&path);
    rig.wait_phase("Done");
    let text = std::fs::read_to_string(&path).expect("the file was written");
    assert!(text.starts_with("# Data dictionary: warehouse.public\n"), "{text}");
    assert!(text.contains("- **Connection:** Postgres fixture") && text.contains("- tablex 0."), "{text}");
    assert!(text.contains("## `orders`") && text.contains("## `recent`") && !text.contains("customers`\n"), "{text}");
    assert!(text.contains("| 3 | `note` | `text` | yes |  |  | Free \\| text |"), "{text}");
    assert!(text.contains("CREATE VIEW recent AS SELECT name FROM customers"), "the view's source");
    assert!(!text.contains("Foreign keys"), "the foreign keys were left out");
    assert!(!text.contains("localhost") && !text.contains("127.0.0.1"), "no host reaches the file");
    // Only the chosen objects were described, each on the dedicated session, and it went when the run ended.
    let state = rig.server.lock().unwrap();
    assert_eq!(state.described, ["orders", "recent"]);
    assert_eq!(state.closed, state.opened, "every session is let go of");
    drop(state);
    // The end: where it is saved, and Open / Reveal.
    for selector in ["dd-done", "dd-open", "dd-reveal", "dd-close"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector}");
    }
    assert_eq!(rig.snapshot().done_path.as_deref(), Some(path.as_path()));
    rig.click("dd-close");
    assert!(rig.visual.debug_bounds("dd-close").is_none());
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[gpui::test]
fn the_format_select_writes_html_and_an_object_that_fails_is_listed_with_its_error(cx: &mut TestAppContext) {
    let mut rig = dd_rig(cx);
    rig.server.lock().unwrap().fail_on = Some("ledger".into());
    rig.open();
    // The Select: opens with its two options, applies HTML, closes, reopens on it.
    rig.click("dd-format");
    assert_eq!(open_menu_pitch(rig.visual, "dd-format", 140.0, false, SELECT_ITEM_PITCH), Some(OpenMenu { rows: 2, cursor: Some(0) }));
    click_select_option(rig.visual, "dd-format", 22.0, 1);
    assert_eq!(rig.snapshot().format, "HTML");
    assert_eq!(open_menu_pitch(rig.visual, "dd-format", 140.0, false, SELECT_ITEM_PITCH), None, "choosing closes it");
    rig.click("dd-format");
    assert_eq!(open_menu_pitch(rig.visual, "dd-format", 140.0, false, SELECT_ITEM_PITCH), Some(OpenMenu { rows: 2, cursor: Some(1) }));
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    let path = dd_temp("dictionary.html");
    rig.export_to(&path);
    rig.wait_phase("Done");
    let html = std::fs::read_to_string(&path).unwrap();
    assert!(html.starts_with("<!doctype html>") && html.contains("prefers-color-scheme:dark") && !html.contains("<script"), "{html}");
    assert!(html.contains("<section id=\"obj-3\">\n<h2>ledger</h2>") && html.contains("permission denied for table ledger"), "the failed object is listed with its error");
    assert!(html.contains("<h2>orders</h2>") && html.contains("<details>"), "the run went on");
    assert!(html.contains("<h2>daily</h2>\n<p class=\"facts\">Materialized view</p>") && html.contains("daily_day_idx") && html.contains("SELECT day FROM customers"), "a materialized view has its columns, indexes and definition");
    assert!(rig.visual.debug_bounds("dd-done-failed").is_some(), "the end says how many failed");
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[gpui::test]
fn many_objects_are_read_in_pages_and_the_row_estimates_and_comments_come_from_the_catalog(cx: &mut TestAppContext) {
    let mut rig = dd_rig(cx);
    {
        let mut state = rig.server.lock().unwrap();
        state.bulk = true;
        state.objects = (0..10).map(|n| (format!("t{n:02}"), false, dd_table(vec![dd_column("id", "integer", true)]))).collect();
    }
    rig.open();
    // The catalog read of the sizes and comments: a table sized and commented, through the injected catalog session.
    rig.app.update(rig.visual, |this, _| {
        this.table_stats_injected = Some(std::sync::Arc::new(|_: Option<&str>| -> Box<dyn crate::sql_account::catalog::CatalogSession + Send> {
            struct Catalog;
            impl crate::sql_account::catalog::CatalogSession for Catalog {
                fn rows(&mut self, _: &str) -> Result<crate::sql_account::catalog::TextRows, crate::sql_account::catalog::ReadError> {
                    Ok(vec![vec![Some("t03".into()), Some("r".into()), Some("1500".into()), Some("8192".into()), Some("Third table".into())]])
                }
            }
            Box::new(Catalog)
        }));
    });
    let path = dd_temp("many.md");
    rig.export_to(&path);
    rig.wait_phase("Done");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!((0..10).all(|n| text.contains(&format!("## `t{n:02}`"))));
    assert!(text.contains("> Third table") && text.contains("Rows (estimate): ~1,500"), "{text}");
    assert!(rig.server.lock().unwrap().described.is_empty(), "the pages described everything: nothing was asked one by one");
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[gpui::test]
fn a_write_error_keeps_the_dialog_open_with_the_error_and_cancel_stops_a_slow_read(cx: &mut TestAppContext) {
    let mut rig = dd_rig(cx);
    rig.open();
    // A folder that does not exist: the write fails, the dialog stays, the choices stay.
    let missing = dd_temp("gone").parent().unwrap().join("no-such-folder").join("out.md");
    rig.click("dd-include-rows");
    rig.export_to(&missing);
    rig.wait_phase("Choosing");
    let snapshot = rig.snapshot();
    assert!(snapshot.error.as_deref().is_some_and(|error| error.contains("Could not write") && error.contains("out.md")), "{:?}", snapshot.error);
    assert_eq!(snapshot.include, (true, true, true, false));
    assert!(rig.visual.debug_bounds("dd-error").is_some());
    // Cancel while a description waits: progress is shown, Cancel returns to the choices, and no file is written.
    rig.server.lock().unwrap().hold = true;
    let path = dd_temp("cancelled.md");
    rig.export_to(&path);
    assert!(rig.visual.debug_bounds("dd-progress").is_some());
    assert!(rig.snapshot().phase.starts_with("Working"));
    rig.click("dd-cancel-run");
    assert_eq!(rig.snapshot().phase, "Choosing");
    rig.server.lock().unwrap().hold = false;
    std::thread::sleep(std::time::Duration::from_millis(100));
    settle(rig.visual);
    assert!(!path.exists(), "a cancelled export writes nothing");
    assert_eq!(rig.snapshot().phase, "Choosing");
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[gpui::test]
fn a_connection_row_offers_the_export_only_when_it_has_one_database_to_speak_of(cx: &mut TestAppContext) {
    let mut rig = dd_rig(cx);
    let connection = NavigatorNodeId::Connection { connection: OA_PG.into() };
    let set_uri = |rig: &mut DdRig<'_>, uri: &str| {
        let uri = uri.to_owned();
        rig.app.update(rig.visual, |this, _| {
            for saved in this.saved_connections.iter_mut().filter(|saved| saved.matches_id(OA_PG)) {
                saved.uri = uri.clone();
            }
        });
    };
    // No database in the URI: PostgreSQL connects to `postgres`, and that is the one database of the connection.
    set_uri(&mut rig, "postgres://reader@db.example.test:5432");
    let scope = rig.app.read_with(rig.visual, |this, _| this.data_dictionary_scope_of(&connection));
    assert!(matches!(&scope, Some(crate::app::data_dictionary::Scope::Sql(namespace)) if namespace.database == "postgres"), "{scope:?}");
    // A connection that is not a SQL one has none to offer.
    assert!(rig.app.read_with(rig.visual, |this, _| this.data_dictionary_scope_of(&NavigatorNodeId::Connection { connection: crate::ui_fixture::MONGO_ID.into() }).is_none()));
    set_uri(&mut rig, "postgres://reader@db.example.test:5432/warehouse");
    let scope = rig.app.read_with(rig.visual, |this, _| this.data_dictionary_scope_of(&connection));
    assert!(matches!(&scope, Some(crate::app::data_dictionary::Scope::Sql(namespace)) if (namespace.database.as_str(), namespace.schema.as_str()) == ("warehouse", "public")), "{scope:?}");
    // The connection's own menu offers it, and the dialog opens on that database.
    let label = rig.app.read_with(rig.visual, |this, _| this.navigator.visible_rows().iter().find(|row| row.id == connection).map(|row| row.label.clone()).expect("the connection row"));
    right_click_label(&rig.app, rig.visual, &label);
    click_debug_button(rig.visual, "connection-menu-data-dictionary");
    rig.wait_listed();
    assert!(rig.visual.debug_bounds("dd-export").is_some());
    assert_eq!(rig.snapshot().names.len(), 5);
}

#[gpui::test]
fn an_empty_schema_says_so_and_cannot_be_exported(cx: &mut TestAppContext) {
    let mut rig = dd_rig(cx);
    rig.server.lock().unwrap().objects.clear();
    rig.open();
    assert!(rig.visual.debug_bounds("dd-empty").is_some());
    rig.click("dd-export");
    assert!(!rig.visual.did_prompt_for_new_path());
}

// ---- MongoDB ---------------------------------------------------------------------------------------------------------------------

struct DdMongo;

impl MongoSource for DdMongo {
    fn collections(&mut self) -> Result<Vec<String>, String> {
        Ok(vec!["events".into(), "orders".into()])
    }

    fn validator(&mut self, collection: &str) -> Result<Option<String>, String> {
        Ok((collection == "orders" || collection == "fixture_collection_00").then(|| "{\n  \"$jsonSchema\": { \"required\": [\"qty\"] }\n}".to_owned()))
    }

    fn sample(&mut self, collection: &str, size: u32, _: &std::sync::atomic::AtomicBool) -> Result<Sample, String> {
        if collection == "fixture_collection_01" {
            return Err("not authorized".into());
        }
        Ok(Sample {
            documents: size as usize,
            fields: vec![
                SampledField { path: "_id".into(), types: vec!["objectId"], percent: 100 },
                SampledField { path: "qty".into(), types: vec!["int", "double"], percent: 80 },
            ],
        })
    }

    fn indexes(&mut self, _: &str) -> Result<Vec<MongoIndexInfo>, String> {
        Ok(vec![MongoIndexInfo { name: "qty_-1".into(), keys: vec![("qty".into(), "-1".into())], unique: false, sparse: false, ttl_seconds: None, partial_filter: None }])
    }
}

#[gpui::test]
fn a_mongodb_database_menu_exports_the_sampled_fields_of_its_collections(cx: &mut TestAppContext) {
    let (app, visual) = mongo_admin_app(cx);
    app.update(visual, |this, _| this.data_dictionary_mongo_injected = Some(std::sync::Arc::new(|| -> Box<dyn MongoSource> { Box::new(DdMongo) }) as std::sync::Arc<InjectedMongo>));
    right_click_label(&app, visual, "fixture_db_0");
    click_debug_button(visual, "mongo-menu-data-dictionary");
    settle(visual);
    let dialog = crate::app::data_dictionary::last_dialog().expect("a dialog was opened");
    let snapshot = dialog.read_with(visual, |dialog, cx| dialog.snapshot(cx));
    assert!(snapshot.names.len() >= 2 && snapshot.names.iter().all(|(_, on)| *on), "{snapshot:?}");
    assert!(visual.debug_bounds("dd-sample").is_some(), "MongoDB asks for the sample size");
    assert!(visual.debug_bounds("dd-include-fks").is_none(), "there are no foreign keys to include");
    // A size beyond the maximum is refused at the input, before the save panel.
    oa_click(visual, "dd-sample");
    visual.simulate_keystrokes("end backspace backspace backspace");
    visual.simulate_input("5000");
    settle(visual);
    oa_click(visual, "dd-export");
    assert!(!visual.did_prompt_for_new_path());
    assert!(dialog.read_with(visual, |dialog, cx| dialog.snapshot(cx).error).is_some_and(|error| error.contains("1000")));
    visual.simulate_keystrokes("end backspace backspace backspace backspace backspace backspace backspace");
    visual.simulate_input("250");
    settle(visual);
    let path = dd_temp("mongo.md");
    oa_click(visual, "dd-export");
    assert!(visual.did_prompt_for_new_path());
    let chosen = path.clone();
    visual.simulate_new_path_selection(move |_| Some(chosen.clone()));
    settle(visual);
    wait_until(visual, "the file", |visual| dialog.read_with(visual, |dialog, cx| dialog.snapshot(cx).phase == "Done"));
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("# Data dictionary: fixture_db_0\n") && text.contains("*Collection*") && text.contains("*Sampled, 250 documents*"), "{text}");
    assert!(text.contains("| 2 | `qty` | `int, double` | yes |  |  | 80% of the documents |"), "{text}");
    assert!(text.contains("| `qty_-1` | `qty (-1)` | no |  |"), "{text}");
    assert!(text.contains("**Could not be read:** not authorized"), "a collection that cannot be sampled is listed with its error: {text}");
    assert!(text.contains("**Validator**\n\n```json\n{\n  \"$jsonSchema\": { \"required\": [\"qty\"] }\n}\n```"), "the validator: {text}");
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[gpui::test]
fn a_mongodb_database_the_tree_has_not_loaded_is_listed_through_the_session(cx: &mut TestAppContext) {
    let (app, visual) = mongo_admin_app(cx);
    app.update(visual, |this, _| this.data_dictionary_mongo_injected = Some(std::sync::Arc::new(|| -> Box<dyn MongoSource> { Box::new(DdMongo) }) as std::sync::Arc<InjectedMongo>));
    // A database row the tree has not opened: its collections come from the session, not from the tree.
    let id = NavigatorNodeId::Provider { connection: crate::ui_fixture::MONGO_ID.into(), node: "database:unopened".into() };
    assert!(app.read_with(visual, |this, _| this.navigator.loaded_children(&id).is_none()), "the tree has not loaded the collections");
    visual.update(|window, cx| {
        app.update(cx, |this, cx| {
            let scope = crate::app::data_dictionary::Scope::Mongo { id: id.clone(), connection: crate::ui_fixture::MONGO_ID.into(), database: "unopened".into() };
            this.open_data_dictionary(scope, window, cx)
        })
    });
    let dialog = crate::app::data_dictionary::last_dialog().expect("a dialog was opened");
    wait_until(visual, "the collections", |visual| dialog.read_with(visual, |dialog, cx| !dialog.snapshot(cx).loading));
    settle(visual);
    let names = dialog.read_with(visual, |dialog, cx| dialog.snapshot(cx).names);
    assert_eq!(names, [("events".to_owned(), true), ("orders".to_owned(), true)]);
}
