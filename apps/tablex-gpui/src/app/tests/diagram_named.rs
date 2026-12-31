// Named (free-form) diagrams: created from the palette command and the dialogs, filled with tables of any
// schema, listed, renamed, duplicated, deleted, kept in the app database, edited through the review of
// the structure changes, and exported. The catalog is the fixture one (Chinook-like); I/O is injected.

use crate::app::results::diagram::model::TableRef as NdTableRef;
use crate::app::results::diagram::store::{Home as NdHome, LayoutStore as NdStore};

const ND_CONNECTION: &str = crate::ui_fixture::SQLITE_ID;

fn nd_table(schema: &str, name: &str) -> NdTableRef {
    NdTableRef { database: "main".into(), schema: Some(schema.into()), table: name.into() }
}

/// An app with the diagram catalog, a store in a folder of its own, and every table described except `Gone`.
fn nd_app<'a>(cx: &'a mut TestAppContext, label: &str) -> (gpui::Entity<AppRoot>, &'a mut gpui::VisualTestContext, std::path::PathBuf) {
    cx.dispatcher.allow_parking();
    let (app, visual) = context_test_app(cx, "database-diagram", "populated");
    visual.simulate_resize(gpui::size(gpui::px(1400.0), gpui::px(850.0)));
    let dir = d1_temp_dir(label);
    d1_use_store(&app, visual, &dir);
    app.update(visual, |this, _| {
        this.diagram.injected = Some(std::sync::Arc::new(|table: &NdTableRef| {
            if table.table == "Gone" {
                return Err(crate::app::results::diagram::data::FIXTURE_NOT_FOUND.to_owned());
            }
            crate::ui_fixture_diagram::table_properties(&table.table)
        }));
    });
    settle(visual);
    (app, visual, dir)
}

fn nd_create(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, name: &str) -> (String, u64) {
    let id = app.update(visual, |this, cx| {
        this.create_named_diagram(ND_CONNECTION, name, Some(NdHome { database: "main".into(), schema: Some("main".into()) }), cx)
    });
    settle(visual);
    let tab = app.read_with(visual, |this, _| this.workspace.active_tab().unwrap().id);
    (id, tab)
}

fn nd_add(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &str, tables: &[NdTableRef]) -> usize {
    let added = app.update(visual, |this, cx| this.add_to_named_diagram(id, tables, cx));
    settle(visual);
    added
}

fn nd_names(view: &gpui::Entity<DiagramView>, visual: &mut gpui::VisualTestContext) -> Vec<String> {
    view.read_with(visual, |view, _| {
        view.snapshot.as_ref().map(|s| s.graph.entities.iter().map(|e| e.table.table.clone()).collect()).unwrap_or_default()
    })
}

fn nd_wait_loaded(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, tab: u64) {
    let app = app.clone();
    wait_until(visual, "the named diagram to load", |visual| {
        app.read_with(visual, |this, _| {
            this.schema_diagram_graph(tab).is_some_and(|s| s.progress.is_none() && s.graph.entities.iter().all(|e| e.state != DiagramEntityState::Loading))
        })
    });
    settle(visual);
}

fn nd_members(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &str) -> Vec<String> {
    app.read_with(visual, |this, _| this.diagram.named.get(id).map(|d| d.members.iter().map(|m| format!("{}.{}", m.schema.clone().unwrap_or_default(), m.table)).collect()).unwrap_or_default())
}

#[gpui::test]
fn a_new_diagram_opens_empty_and_takes_tables_from_two_schemas_and_a_table_that_is_gone_shows_as_missing(cx: &mut TestAppContext) {
    let (app, visual, dir) = nd_app(cx, "named-fill");
    let (id, tab) = nd_create(&app, visual, "Sales");
    // The tab is the diagram's: its object slot holds the id, its title the name.
    app.read_with(visual, |this, _| {
        let tab = this.workspace.tab(tab).unwrap();
        assert_eq!((tab.kind, tab.collection.as_str(), tab.title.as_str()), (crate::workspace::TabKind::Diagram, id.as_str(), "Sales"));
    });
    wait_until(visual, "the empty state", |visual| visual.debug_bounds("diagram-named-empty").is_some());
    assert!(visual.debug_bounds("diagram-add-table").is_some(), "the toolbar offers Add table");

    // Tables of two schemas, one that the server does not have.
    assert_eq!(nd_add(&app, visual, &id, &[nd_table("sales", "Album"), nd_table("music", "Artist"), nd_table("music", "Gone")]), 3);
    assert_eq!(nd_add(&app, visual, &id, &[nd_table("sales", "Album")]), 0, "a table already in is not added twice");
    nd_wait_loaded(&app, visual, tab);
    let view = diagram_view(&app, visual);
    assert_eq!(nd_names(&view, visual).len(), 3);
    view.read_with(visual, |view, _| {
        let graph = &view.snapshot.as_ref().unwrap().graph;
        let state = |name: &str| graph.entities.iter().find(|e| e.table.table == name).unwrap().state.clone();
        assert_eq!(state("Gone"), DiagramEntityState::Missing, "a table dropped on the server is missing, not an error");
        assert_eq!(state("Album"), DiagramEntityState::Ready);
        // Two schemas: the labels say which.
        assert!(graph.entities.iter().any(|e| e.label == "sales.Album"));
    });
    assert!(visual.debug_bounds("diagram-named-empty").is_none());
    app.read_with(visual, |this, _| {
        assert!(!(0..this.error_log.log.len()).filter_map(|i| this.error_log.log.get(i)).any(|e| e.area == crate::error_log::Area::Diagram), "a missing table is not logged as an error");
    });
    std::fs::remove_dir_all(dir).ok();
}

#[gpui::test]
fn add_table_opens_the_picker_for_this_diagram_and_the_table_chosen_joins_it(cx: &mut TestAppContext) {
    let (app, visual, dir) = nd_app(cx, "named-pick");
    let (id, tab) = nd_create(&app, visual, "Sales");
    diagram_click(visual, "diagram-named-add");
    wait_until(visual, "the picker", |visual| visual.debug_bounds("goto-list").is_some());
    // The choice comes back as a navigator row of the diagram's connection.
    let chosen = crate::navigator::NavigatorNodeId::Object { connection: ND_CONNECTION.into(), database: "main".into(), schema: "sales".into(), object: "Track".into() };
    app.update(visual, |this, cx| this.goto_object_node(&chosen, cx));
    settle(visual);
    assert_eq!(nd_members(&app, visual, &id), ["sales.Track"]);
    // A row of another connection is refused with a notice, not added.
    let foreign = crate::navigator::NavigatorNodeId::Object { connection: "another".into(), database: "main".into(), schema: "sales".into(), object: "Album".into() };
    app.update(visual, |this, cx| this.named_diagram_add_node(tab, &foreign, cx));
    assert_eq!(nd_members(&app, visual, &id), ["sales.Track"]);
    assert!(app.read_with(visual, |this, _| this.sidebar.notice.is_some()));
    std::fs::remove_dir_all(dir).ok();
}

#[gpui::test]
fn remove_from_diagram_takes_the_table_out_of_the_list_only_and_add_related_brings_its_neighbours(cx: &mut TestAppContext) {
    let (app, visual, dir) = nd_app(cx, "named-remove");
    let (id, tab) = nd_create(&app, visual, "Sales");
    nd_add(&app, visual, &id, &[nd_table("main", "Track"), nd_table("main", "Album")]);
    nd_wait_loaded(&app, visual, tab);
    let view = diagram_view(&app, visual);
    view.update(visual, |view, cx| view.toggle_panel(crate::app::results::diagram::view::Panel::Inspector, cx));
    let track = d2_entity(&view, visual, "Track");

    // Add related tables from the entity's menu: the foreign keys of Track (Album, Genre, MediaType, ...).
    let bounds = visual.debug_bounds(d3_sel(format!("diagram-entity-{track}"))).unwrap();
    visual.simulate_click(bounds.origin + gpui::point(gpui::px(30.0), gpui::px(8.0)), Default::default());
    settle(visual);
    let before = nd_members(&app, visual, &id).len();
    app.update(visual, |this, cx| {
        let table = nd_table("main", "Track");
        this.add_related_to_named(tab, &table, cx)
    });
    settle(visual);
    nd_wait_loaded(&app, visual, tab);
    let after = nd_members(&app, visual, &id);
    assert!(after.len() > before, "the neighbours of Track joined: {after:?}");
    assert!(after.contains(&"main.Genre".to_string()) && after.contains(&"main.MediaType".to_string()), "{after:?}");

    // Remove the selected table with the inspector's button.
    let track = d2_entity(&view, visual, "Track");
    let bounds = visual.debug_bounds(d3_sel(format!("diagram-entity-{track}"))).unwrap();
    visual.simulate_click(bounds.origin + gpui::point(gpui::px(30.0), gpui::px(8.0)), Default::default());
    settle(visual);
    diagram_click(visual, "inspector-remove-table");
    nd_wait_loaded(&app, visual, tab);
    assert!(!nd_members(&app, visual, &id).contains(&"main.Track".to_string()));
    assert!(!nd_names(&view, visual).contains(&"Track".to_string()), "the diagram no longer shows it");
    std::fs::remove_dir_all(dir).ok();
}

#[gpui::test]
fn the_diagrams_dialog_opens_renames_duplicates_and_deletes(cx: &mut TestAppContext) {
    let (app, visual, dir) = nd_app(cx, "named-dialog");
    let (id, tab) = nd_create(&app, visual, "Sales");
    nd_add(&app, visual, &id, &[nd_table("main", "Album")]);
    app.update(visual, |this, cx| {
        this.create_named_diagram(ND_CONNECTION, "Audit", None, cx);
    });
    settle(visual);

    // Listed by name; Open activates the tab again.
    app.update_in(visual, |this, window, cx| this.open_diagrams_dialog(ND_CONNECTION, window, cx));
    settle(visual);
    assert!(visual.debug_bounds("diagrams-row-0").is_some() && visual.debug_bounds("diagrams-row-1").is_some());
    assert!(visual.debug_bounds("diagrams-row-2").is_none());
    diagram_click(visual, "diagrams-open-1");
    assert!(visual.debug_bounds("diagrams-row-0").is_none(), "Open closes the dialog");
    assert_eq!(app.read_with(visual, |this, _| this.workspace.active_tab().unwrap().title.clone()), "Sales");

    // Rename: the name dialog checks the name; the tab, the list and the stored document follow.
    app.update_in(visual, |this, window, cx| this.open_diagrams_dialog(ND_CONNECTION, window, cx));
    settle(visual);
    diagram_click(visual, "diagrams-rename-1");
    oa_type(visual, "diagram-name-input", "audit");
    diagram_click(visual, "diagram-name-submit");
    assert!(visual.debug_bounds("diagram-name-error").is_some(), "another diagram has that name");
    oa_type(visual, "diagram-name-input", "Revenue");
    diagram_click(visual, "diagram-name-submit");
    assert!(visual.debug_bounds("diagram-name-input").is_none());
    assert_eq!(app.read_with(visual, |this, _| this.workspace.tab(tab).unwrap().title.clone()), "Revenue");
    let store = NdStore::new(dir.clone());
    wait_until(visual, "the name to be stored", |_| store.list_named().unwrap().iter().any(|d| d.name == "Revenue"));

    // Duplicate, then delete the copy (two clicks) and the diagram open in a tab (its tab closes).
    app.update_in(visual, |this, window, cx| this.open_diagrams_dialog(ND_CONNECTION, window, cx));
    settle(visual);
    diagram_click(visual, "diagrams-duplicate-1");
    let names: Vec<String> = app.read_with(visual, |this, _| this.named_diagrams_of(ND_CONNECTION).into_iter().map(|d| d.name).collect());
    assert_eq!(names, ["Audit", "Revenue", "Revenue copy"]);
    wait_until(visual, "the copy to be stored", |_| store.list_named().unwrap().len() == 3);
    diagram_click(visual, "diagrams-delete-2");
    assert_eq!(app.read_with(visual, |this, _| this.named_diagrams_of(ND_CONNECTION).len()), 3, "the first click asks");
    diagram_click(visual, "diagrams-delete-2");
    assert_eq!(app.read_with(visual, |this, _| this.named_diagrams_of(ND_CONNECTION).len()), 2);
    diagram_click(visual, "diagrams-delete-1");
    diagram_click(visual, "diagrams-delete-1");
    assert!(app.read_with(visual, |this, _| this.workspace.tab(tab).is_none()), "the tab of a deleted diagram closes");
    wait_until(visual, "the documents to go", |_| store.list_named().unwrap().len() == 1);
    std::fs::remove_dir_all(dir).ok();
}

#[gpui::test]
fn the_palette_commands_ask_for_a_name_and_list_the_diagrams_of_the_selected_connection(cx: &mut TestAppContext) {
    let (app, visual, dir) = nd_app(cx, "named-palette");
    app.update(visual, |this, cx| {
        this.navigator.select(crate::navigator::NavigatorNodeId::Connection { connection: ND_CONNECTION.into() });
        cx.notify();
    });
    app.update_in(visual, |this, window, cx| {
        crate::app::command_palette::StaticAction::NewDiagram.run(this, window, cx);
    });
    settle(visual);
    assert!(visual.debug_bounds("diagram-name-input").is_some(), "New Diagram asks for the name");
    oa_type(visual, "diagram-name-input", "From palette");
    diagram_click(visual, "diagram-name-submit");
    assert_eq!(app.read_with(visual, |this, _| this.workspace.active_tab().unwrap().title.clone()), "From palette");
    app.update_in(visual, |this, window, cx| {
        crate::app::command_palette::StaticAction::OpenDiagram.run(this, window, cx);
    });
    settle(visual);
    assert!(visual.debug_bounds("diagrams-row-0").is_some(), "Open Diagram lists it");
    std::fs::remove_dir_all(dir).ok();
}

#[gpui::test]
fn diagrams_come_back_after_a_restart_with_their_tables_and_a_restored_tab_finds_its_diagram(cx: &mut TestAppContext) {
    let (app, visual, dir) = nd_app(cx, "named-restart");
    let (id, _) = nd_create(&app, visual, "Sales");
    nd_add(&app, visual, &id, &[nd_table("main", "Album"), nd_table("main", "Artist")]);
    let store = NdStore::new(dir.clone());
    wait_until(visual, "the tables to be stored", |_| store.list_named().unwrap().first().is_some_and(|d| d.members.len() == 2));

    // A new app on the same store (the registry is read again off the UI thread).
    app.update(visual, |this, cx| {
        this.diagram.named = Default::default();
        this.start_named_diagrams_load(cx);
    });
    wait_until(visual, "the diagrams to be read", |visual| app.read_with(visual, |this, _| this.diagram.named.loaded));
    assert_eq!(nd_members(&app, visual, &id), ["main.Album", "main.Artist"]);
    // The tab that was open is the diagram's again, and loads.
    let tab = app.read_with(visual, |this, _| this.workspace.active_tab().unwrap().id);
    nd_wait_loaded(&app, visual, tab);
    let view = diagram_view(&app, visual);
    assert_eq!(nd_names(&view, visual).len(), 2);

    // A tab whose diagram was deleted says so, and does not draw anything.
    app.update(visual, |this, cx| {
        this.diagram.named.list.clear();
        cx.notify();
    });
    settle(visual);
    assert!(visual.debug_bounds("diagram-gone").is_some());
    std::fs::remove_dir_all(dir).ok();
}

#[gpui::test]
fn a_new_table_staged_in_a_named_diagram_is_applied_through_the_review_and_joins_the_diagram(cx: &mut TestAppContext) {
    let (app, visual, dir) = nd_app(cx, "named-apply");
    let (id, tab) = nd_create(&app, visual, "Sales");
    nd_add(&app, visual, &id, &[nd_table("main", "Album"), nd_table("main", "Artist")]);
    nd_wait_loaded(&app, visual, tab);
    let ran = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let log = ran.clone();
    app.update(visual, |this, _| {
        this.diagram.injected_exec = Some(std::sync::Arc::new(move |sql: &str, _: &crate::app::structure_edit::apply::ApplyControl| {
            log.lock().unwrap().push(sql.to_owned());
            Ok(())
        }));
    });
    let view = diagram_view(&app, visual);
    assert!(view.read_with(visual, |view, _| view.editable()), "the diagram is editable: {:?}", view.read_with(visual, |view, _| view.edit_disabled_reason().map(str::to_owned)));

    // Right-click the empty canvas: Add note, New table, Add table...
    let empty = d2_empty_point(&view, visual);
    d2_right_click(visual, empty);
    visual.simulate_keystrokes("down down enter");
    settle(visual);
    assert_eq!(view.read_with(visual, |view, _| view.pending_count()), 1, "staged, nothing sent");
    assert!(ran.lock().unwrap().is_empty());

    // The review lists the SQL of the dialect; Apply runs it.
    open_review(visual, "diagram-changes");
    diagram_click(visual, "changes-apply");
    wait_until(visual, "the apply to finish", |visual| view.read_with(visual, |view, _| view.session.draft.is_empty()));
    assert!(ran.lock().unwrap().iter().any(|sql| sql.starts_with("CREATE TABLE")), "{:?}", ran.lock().unwrap());
    settle(visual);
    let members = nd_members(&app, visual, &id);
    assert!(members.iter().any(|m| m.starts_with("main.new_table")), "the created table is a member now: {members:?}");
    std::fs::remove_dir_all(dir).ok();
}

#[gpui::test]
fn the_ddl_export_of_a_diagram_lists_parents_first_and_says_when_the_engine_gives_none(cx: &mut TestAppContext) {
    let (app, visual, dir) = nd_app(cx, "named-ddl");
    let (id, tab) = nd_create(&app, visual, "Sales");
    // The fixture catalog carries a statement per table, as the drivers do.
    app.update(visual, |this, _| {
        this.diagram.injected = Some(std::sync::Arc::new(|table: &NdTableRef| {
            let mut properties = crate::ui_fixture_diagram::table_properties(&table.table)?;
            properties.ddl = Some(format!("CREATE TABLE {} ()", table.table));
            Ok(properties)
        }));
    });
    nd_add(&app, visual, &id, &[nd_table("main", "Track"), nd_table("main", "Album"), nd_table("main", "Artist")]);
    nd_wait_loaded(&app, visual, tab);
    let view = diagram_view(&app, visual);
    let exported = std::rc::Rc::new(std::cell::RefCell::new(None));
    let sink = exported.clone();
    visual.update(|_, app| {
        app.subscribe(&view, move |_, event: &crate::app::results::diagram::view::DiagramEvent, _| {
            if let crate::app::results::diagram::view::DiagramEvent::ExportDdl { file_name, tables } = event {
                *sink.borrow_mut() = Some((file_name.clone(), tables.clone()));
            }
        })
        .detach();
    });
    view.update(visual, |view, cx| view.export_ddl(cx));
    let (file, tables) = exported.borrow().clone().expect("the export event");
    let order: Vec<&str> = tables.iter().map(|t| t.table.as_str()).collect();
    let position = |name: &str| order.iter().position(|t| *t == name).unwrap();
    assert!(position("Artist") < position("Album") && position("Album") < position("Track"), "parents first: {order:?}");
    assert_eq!(file, "Sales.sql");
    std::fs::remove_dir_all(dir).ok();
}

// ---- live: a diagram across two schemas, a table and a key from the diagram, apply, re-read -------------------------
//
//   TABLEX_TEST_PG_URI=postgres://USER:PW@HOST:PORT/DB   TABLEX_TEST_MYSQL_URI=mysql://USER:PW@HOST:PORT/DB
//     cargo nextest run -p tablex-gpui --run-ignored only --test-threads 1 live_named_diagram
//
// The two namespaces (schemas on PostgreSQL, databases on MySQL) and their tables have a unique `cf_nd_` name and are dropped again.

fn nd_live(cx: &mut TestAppContext, kind: ConnectionKind, driver: (&'static str, &'static str), env: &str) {
    use crate::app::results::diagram::view::Panel;
    let Ok(uri) = std::env::var(env) else {
        eprintln!("skipped: set {env} to a dedicated test server URI");
        return;
    };
    let postgres = kind == ConnectionKind::Postgres;
    let database = uri.rsplit('/').next().unwrap().split('?').next().unwrap().to_string();
    let suffix = &uuid::Uuid::new_v4().to_simple().to_string()[..8];
    let (a, b) = (format!("cf_nd_{suffix}_a"), format!("cf_nd_{suffix}_b"));
    let mut rig = nav_rig(cx, kind, driver, &uri);
    // The toolbar keeps Changes (N) in view from this width on.
    rig.visual.simulate_resize(gpui::size(gpui::px(1800.0), gpui::px(900.0)));
    let key = rig.key.clone();
    let (create, drop): (&str, fn(&str) -> String) = if postgres {
        ("CREATE SCHEMA", |name| format!("DROP SCHEMA IF EXISTS {name} CASCADE"))
    } else {
        ("CREATE DATABASE", |name| format!("DROP DATABASE IF EXISTS {name}"))
    };
    let _cleanup = OaCleanup(rig.session.clone(), vec![drop(&b), drop(&a)]);
    for namespace in [&a, &b] {
        run_confirmed(&mut rig, &format!("{create} {namespace}"));
    }
    run_confirmed(&mut rig, &format!("CREATE TABLE {a}.customers (id integer primary key, name varchar(40))"));
    run_confirmed(&mut rig, &format!("CREATE TABLE {b}.orders (id integer primary key, customer_id integer)"));
    // The tables as the sidebar names them: a PostgreSQL schema is the schema of its tables, a MySQL database is both.
    let at = |namespace: &str, table: &str| NdTableRef {
        database: if postgres { database.clone() } else { namespace.to_owned() },
        schema: Some(namespace.to_owned()),
        table: table.to_owned(),
    };

    // A diagram of the connection with a table of each namespace.
    let home = NdHome { database: at(&a, "x").database, schema: Some(a.clone()) };
    let id = rig.app.update(rig.visual, |this, cx| this.create_named_diagram(&key, "Live", Some(home), cx));
    let added = nd_add(&rig.app, rig.visual, &id, &[at(&a, "customers"), at(&b, "orders")]);
    assert_eq!(added, 2);
    let tab = rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().id);
    nd_wait_loaded(&rig.app, rig.visual, tab);
    let view = diagram_view(&rig.app, rig.visual);
    view.read_with(rig.visual, |view, _| {
        let graph = &view.snapshot.as_ref().unwrap().graph;
        assert!(graph.entities.iter().all(|e| e.state == DiagramEntityState::Ready), "described by the real driver: {:?}", graph.entities.iter().map(|e| (&e.label, &e.state)).collect::<Vec<_>>());
        assert_eq!(graph.entities.iter().map(|e| e.label.clone()).collect::<Vec<_>>(), [format!("{a}.customers"), format!("{b}.orders")], "two namespaces: the labels say which");
        assert!(graph.relations.is_empty());
        assert!(view.editable(), "{:?}", view.edit_disabled_reason());
    });

    // Stage a key between the two tables (drawn, then made a real one) and a new table, from the diagram.
    view.update(rig.visual, |view, cx| view.toggle_panel(Panel::Inspector, cx));
    settle(rig.visual);
    d2_link_named(&view, rig.visual, ("orders", "customer_id"), ("customers", "id"));
    d3_select(&view, rig.visual, "orders");
    let logical = view.read_with(rig.visual, |view, _| {
        view.snapshot.as_ref().unwrap().graph.relations.iter().position(|r| matches!(r.origin, RelationOrigin::Logical(_))).expect("the drawn relationship")
    });
    diagram_click(rig.visual, d3_sel(format!("inspector-promote-fk-{logical}")));
    let empty = d2_empty_point(&view, rig.visual);
    d2_right_click(rig.visual, empty);
    rig.visual.simulate_keystrokes("down down enter");
    settle(rig.visual);
    let titles = d3_titles(&view, rig.visual);
    assert_eq!(titles.len(), 2, "{titles:?}");
    assert!(titles.iter().any(|t| t.starts_with("Add foreign key")) && titles.iter().any(|t| t.starts_with("Create table")), "{titles:?}");
    // Nothing reached the server yet.
    assert_eq!(live_count(&mut rig, &format!("SELECT count(*) FROM information_schema.tables WHERE table_schema = '{a}' AND table_name = 'new_table'")), "0");

    // The count ran in the SQL tab; back to the diagram.
    rig.app.update(rig.visual, |this, cx| this.activate_tab_ui(tab, cx));
    settle(rig.visual);
    // Review, then Apply: the generated SQL of the dialect runs.
    open_review(rig.visual, "diagram-changes");
    let script = d3_copy_sql(rig.visual);
    assert!(script.contains("FOREIGN KEY") && script.contains("CREATE TABLE"), "{script}");
    diagram_click(rig.visual, "changes-apply");
    wait_until(rig.visual, "the apply to finish", |visual| view.read_with(visual, |view, _| view.session.draft.is_empty()));
    assert_eq!(live_count(&mut rig, &format!("SELECT count(*) FROM information_schema.table_constraints WHERE constraint_type = 'FOREIGN KEY' AND table_schema = '{b}' AND table_name = 'orders'")), "1");
    assert_eq!(live_count(&mut rig, &format!("SELECT count(*) FROM information_schema.tables WHERE table_schema = '{a}' AND table_name = 'new_table'")), "1");

    // The diagram read the tables again: the key is the server's, the new table is in the diagram.
    rig.app.update(rig.visual, |this, cx| this.activate_tab_ui(tab, cx));
    nd_wait_loaded(&rig.app, rig.visual, tab);
    wait_until(rig.visual, "the diagram to show the new table", |visual| nd_names(&view, visual).contains(&"new_table".to_owned()));
    view.read_with(rig.visual, |view, _| {
        let graph = &view.snapshot.as_ref().unwrap().graph;
        assert_eq!(graph.relations.iter().filter(|r| r.origin == RelationOrigin::Declared).count(), 1, "the key is read back from the catalog");
        assert!(graph.entities.iter().all(|e| e.state == DiagramEntityState::Ready));
    });
    assert!(nd_members(&rig.app, rig.visual, &id).iter().any(|m| m.ends_with(".new_table")));
    // A table dropped on the server is missing in the diagram, not an error.
    run_confirmed(&mut rig, &format!("DROP TABLE {a}.new_table"));
    rig.app.update(rig.visual, |this, cx| {
        this.activate_tab_ui(tab, cx);
        this.refresh_schema_diagram(tab, cx);
    });
    nd_wait_loaded(&rig.app, rig.visual, tab);
    wait_until(rig.visual, "the dropped table to show as missing", |visual| {
        view.read_with(visual, |view, _| view.snapshot.as_ref().is_some_and(|s| s.graph.entities.iter().any(|e| e.table.table == "new_table" && e.state == DiagramEntityState::Missing)))
    });
}

/// The one value of a `SELECT count(*)` run in the rig's SQL tab.
fn live_count(rig: &mut SqlRig<'_>, sql: &str) -> String {
    let tab = rig.tab;
    rig.app.update(rig.visual, |this, cx| this.activate_tab_ui(tab, cx));
    oa_scalar(rig, sql)
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_PG_URI (a PostgreSQL server of its own)"]
fn live_named_diagram_postgres_two_schemas_table_and_key_apply_and_reread(cx: &mut TestAppContext) {
    nd_live(cx, ConnectionKind::Postgres, ("dbengine-postgres", "abi-v2"), "TABLEX_TEST_PG_URI");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_MYSQL_URI (a MySQL server of its own)"]
fn live_named_diagram_mysql_two_databases_table_and_key_apply_and_reread(cx: &mut TestAppContext) {
    nd_live(cx, ConnectionKind::Mysql, ("dbengine-mysql", "abi-v2"), "TABLEX_TEST_MYSQL_URI");
}

/// The diagram of `schema`: the names of its tables, and the lines between them as `child -> parent`.
fn live_schema_diagram(rig: &mut SqlRig<'_>, database: &str, schema: &str) -> (Vec<String>, Vec<String>) {
    let id = crate::navigator::NavigatorNodeId::Schema { connection: rig.key.clone(), database: database.into(), schema: schema.into() };
    let app = rig.app.clone();
    assert!(app.read_with(rig.visual, |this, _| this.diagram_connection_supported(&rig.key)));
    app.update(rig.visual, |this, cx| this.open_diagram_for_node(&id, cx));
    diagram_wait_loaded(&app, rig.visual);
    diagram_view(&app, rig.visual).read_with(rig.visual, |view, _| {
        let graph = &view.snapshot.as_ref().unwrap().graph;
        let name = |at: usize| graph.entities[at].table.table.clone();
        let mut names: Vec<String> = (0..graph.entities.len()).map(name).collect();
        names.sort();
        (names, graph.relations.iter().map(|relation| format!("{} -> {}", name(relation.child.0), name(relation.parent.0))).collect())
    })
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_ORACLE_URI (an Oracle server of its own)"]
fn live_diagram_of_an_oracle_schema_has_its_foreign_keys(cx: &mut TestAppContext) {
    let Some(uri) = vc_uri("TABLEX_TEST_ORACLE_URI") else { return };
    let (parent, child) = (vc_name("CF_DGP").to_uppercase(), vc_name("CF_DGC").to_uppercase());
    let mut rig = nav_rig(cx, ConnectionKind::Oracle, ORACLE_DRIVER, &uri);
    let _cleanup = OaCleanup(rig.session.clone(), vec![format!("DROP TABLE {child} PURGE"), format!("DROP TABLE {parent} PURGE")]);
    run_confirmed(&mut rig, &format!("CREATE TABLE {parent} (ID NUMBER(10) PRIMARY KEY)"));
    run_confirmed(&mut rig, &format!("CREATE TABLE {child} (ID NUMBER(10) PRIMARY KEY, PARENT_ID NUMBER(10) REFERENCES {parent} (ID))"));
    let schema = oa_scalar(&mut rig, "SELECT USER FROM dual");
    let (tables, lines) = live_schema_diagram(&mut rig, &vc_database(&uri), &schema);
    assert!(tables.contains(&parent) && tables.contains(&child), "{tables:?}");
    assert!(lines.contains(&format!("{child} -> {parent}")), "{lines:?}");
}

#[gpui::test]
#[ignore = "needs TABLEX_TEST_SPANNER_ENDPOINT (a Cloud Spanner emulator of its own that may create databases)"]
fn live_diagram_of_a_spanner_database_has_its_foreign_keys(cx: &mut TestAppContext) {
    let Some(endpoint) = vc_uri("TABLEX_TEST_SPANNER_ENDPOINT") else { return };
    let database = SpannerDb::new(&endpoint, false);
    let mut rig = spanner_rig(cx, &database.uri());
    exec_confirmed(&rig.session, "CREATE TABLE parents (id INT64 NOT NULL) PRIMARY KEY (id)");
    exec_confirmed(&rig.session, "CREATE TABLE children (id INT64 NOT NULL, parent_id INT64, CONSTRAINT to_parent FOREIGN KEY (parent_id) REFERENCES parents (id)) PRIMARY KEY (id)");
    let (tables, lines) = live_schema_diagram(&mut rig, &database.name, "");
    assert_eq!((tables, lines), (vec!["children".to_owned(), "parents".to_owned()], vec!["children -> parents".to_owned()]));
}
