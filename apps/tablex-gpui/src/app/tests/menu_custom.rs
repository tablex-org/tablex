// "Customize Menu…": real right-clicks and clicks through the dialog, and what it lists per connection kind.

fn mc_dialog(visual: &mut gpui::VisualTestContext) -> gpui::Entity<super::menu_custom::MenuCustomizer> {
    super::menu_custom::LAST_DIALOG.with(|last| last.borrow().clone()).and_then(|dialog| dialog.upgrade()).unwrap_or_else(|| {
        settle(visual);
        panic!("the dialog is open")
    })
}

/// The entries the open dialog lists, in its order.
fn mc_listed(visual: &mut gpui::VisualTestContext) -> Vec<&'static str> {
    let dialog = mc_dialog(visual);
    dialog.read_with(visual, |dialog, _| dialog.listed().into_iter().map(|at| dialog.rows.0[at].0).collect())
}

/// Picks a place for the entry `id` in the open dialog.
fn mc_place(visual: &mut gpui::VisualTestContext, id: &str, place: &'static str) {
    let row: &'static str = Box::leak(format!("menu-custom-{id}-place").into_boxed_str());
    mr_click(visual, row);
    mr_click(visual, place);
}

#[gpui::test]
fn the_cell_menu_is_arranged_in_its_dialog_kept_and_put_back(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_ITEMS);
    let rig = mr_rig(cx, &db, "items");
    rig.visual.update(|_, cx| cx.set_reduce_motion(true));
    let (app, tab) = (rig.app.clone(), rig.tab);
    // The menu has an entry for foreign keys until the table's are known.
    wait_until(rig.visual, "the keys of the table", |visual| app.read_with(visual, |this, _| this.workspace.runtime(tab).unwrap().columns_panel.props.data.is_some()));
    let before = {
        mr_right_click(rig.visual, 1, MR_NAME);
        super::menu_custom::LAST_ENTRIES.with(|last| last.borrow().clone())
    };
    mr_click(rig.visual, "menu-customize");
    assert_eq!(mc_listed(rig.visual), super::menu_custom::CustomMenu::Cell.spec().iter().map(|(id, _)| *id).collect::<Vec<_>>());

    // Cancel keeps nothing.
    mc_place(rig.visual, "sort-page", "menu-custom-place-hidden");
    mr_click(rig.visual, "menu-custom-cancel");
    app.read_with(rig.visual, |this, _| assert_eq!(this.settings.menus, crate::settings::MenuSettings::default()));

    // Details of the row leave the menu, those of the column go under More, those of the cell move under the column's.
    mr_right_click(rig.visual, 1, MR_NAME);
    mr_click(rig.visual, "menu-customize");
    mc_place(rig.visual, "row-details", "menu-custom-place-hidden");
    mc_place(rig.visual, "column-details", "menu-custom-place-more");
    mr_click(rig.visual, "menu-custom-clear-sort-down");
    mr_click(rig.visual, "menu-custom-save");
    app.read_with(rig.visual, |this, _| {
        let cell = &this.settings.menus.cell;
        assert_eq!(cell.order[2..4], ["cell-details", "clear-sort"]);
        assert_eq!((cell.more.iter().map(String::as_str).collect::<Vec<_>>(), cell.hidden.iter().map(String::as_str).collect::<Vec<_>>()), (vec!["column-details"], vec!["row-details"]));
    });
    mr_right_click(rig.visual, 1, MR_NAME);
    assert!(mr_shows(rig.visual, "grid-menu-cell-details"));
    assert!(!mr_shows(rig.visual, "grid-menu-row-details") && !mr_shows(rig.visual, "grid-menu-column-details"));
    // Up from the top: Customize Menu, then More; into it, and its entry works.
    rig.visual.simulate_keystrokes("up up right enter");
    settle(rig.visual);
    assert!(!mr_shows(rig.visual, "menu-customize"), "the menu closed");
    app.read_with(rig.visual, |this, _| assert_eq!(this.workspace.runtime(tab).unwrap().cell_detail.tab, crate::cell_detail::CellDetailTab::Column));

    // The menu of several rows follows the same choices.
    mr_select_rows(&app, rig.visual, 1, 2);
    mr_right_click(rig.visual, 1, MR_NAME);
    assert!(mr_shows(rig.visual, "grid-menu-clone") && !mr_shows(rig.visual, "grid-menu-column-details"));

    // Back to its own order, and the settings keep nothing of it.
    mr_click(rig.visual, "menu-customize");
    mr_click(rig.visual, "menu-custom-reset");
    mr_click(rig.visual, "menu-custom-save");
    app.read_with(rig.visual, |this, _| assert_eq!(this.settings.menus, crate::settings::MenuSettings::default()));
    mr_select(&app, rig.visual, (3, 1), (3, 1));
    mr_right_click(rig.visual, 1, MR_NAME);
    assert_eq!(super::menu_custom::LAST_ENTRIES.with(|last| last.borrow().clone()), before);
    assert!(mr_shows(rig.visual, "grid-menu-row-details"));
}

#[gpui::test]
fn a_row_of_the_dialog_is_dragged_to_another_place(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_ITEMS);
    let rig = mr_rig(cx, &db, "items");
    rig.visual.update(|_, cx| cx.set_reduce_motion(true));
    mr_right_click(rig.visual, 1, MR_NAME);
    mr_click(rig.visual, "menu-customize");
    let from = rig.visual.debug_bounds("menu-custom-cell-details-handle").unwrap().center();
    let to = rig.visual.debug_bounds("menu-custom-sort-database").unwrap().center();
    rig.visual.simulate_mouse_down(from, MouseButton::Left, Default::default());
    rig.visual.simulate_mouse_move(from + gpui::point(gpui::px(6.0), gpui::px(-6.0)), Some(MouseButton::Left), Default::default());
    rig.visual.simulate_mouse_move(to, Some(MouseButton::Left), Default::default());
    rig.visual.simulate_mouse_up(to, MouseButton::Left, Default::default());
    settle(rig.visual);
    assert_eq!(mc_listed(rig.visual)[..3], ["cell-details", "sort-database", "sort-page"]);
}

/// The submenus follow the connection too: what a database never takes is in none of them.
#[gpui::test]
fn the_formats_of_copy_and_export_are_those_the_database_of_each_kind_takes(cx: &mut TestAppContext) {
    use crate::app::results::export::ContextExportFormat;
    use ConnectionKind::*;
    let db = SqliteDb::new(MR_ITEMS);
    let mut rig = mr_rig(cx, &db, "items");
    let (app, tab) = (rig.app.clone(), rig.tab);
    for kind in ConnectionKind::ALL {
        mr_as_kind(&mut rig, kind);
        mr_select_rows(&app, rig.visual, 0, 1);
        let inserts = !matches!(kind, Elasticsearch | Kafka | Mongodb | Redis | Nats);
        let (exports, hidden) = app.read_with(rig.visual, |this, _| (this.offered_exports(tab), this.hidden_copy_formats(tab)));
        let lists = |format| exports.formats.iter().any(|(offered, _)| *offered == format);
        assert_eq!(lists(ContextExportFormat::Sql), inserts, "{kind:?}");
        assert!(!lists(ContextExportFormat::InsertMany), "{kind:?}: the rows are of a SQL table");
        assert_eq!(exports.formats.len(), if inserts { 10 } else { 9 }, "{kind:?}");
        if !inserts {
            assert!([CopyFormat::SqlInsert, CopyFormat::SqlInsertNoPk, CopyFormat::SqlUpdate].iter().all(|format| hidden.contains(format)), "{kind:?}: {hidden:?}");
        } else if kind != Cassandra {
            assert!(hidden.is_empty(), "{kind:?}: {hidden:?}");
        }
    }
}

/// Export on documents: an insertMany in the place of the SQL INSERT, in the cell's menu, the header's and under the grid.
#[gpui::test]
fn documents_export_and_copy_as_an_insert_many(cx: &mut TestAppContext) {
    let (app, visual) = mr_mongo(cx);
    let name = mr_column(&app, visual, "name");
    for place in ["cell", "header"] {
        let (insert_many, sql, csv) = if place == "cell" { ("grid-export-insert-many", "grid-export-sql", "grid-export-csv") } else { ("header-export-insert-many", "header-export-sql", "header-export-csv") };
        let there = (1..30).any(|downs| {
            if place == "cell" {
                mr_select_rows(&app, visual, 0, 1);
                mr_right_click(visual, 1, name);
            } else {
                open_header_menu(visual, name);
            }
            mr_into_submenu(visual, downs);
            let there = mr_shows(visual, csv);
            if there {
                assert!(mr_shows(visual, insert_many), "{place}");
                assert!(!mr_shows(visual, sql), "{place}: no SQL on documents");
            }
            visual.simulate_keystrokes("escape escape escape");
            settle(visual);
            there
        });
        assert!(there, "the Export submenu of the {place}");
    }

    // Two documents with a staged change: the types are the stored ones, the change is in.
    mr_select_rows(&app, visual, 1, 1);
    mr_right_click(visual, 1, name);
    mr_click(visual, "grid-menu-set-null");
    mr_select_rows(&app, visual, 0, 1);
    app.update(visual, |this, cx| this.copy_insert_many(this.active_id(), cx));
    wait_until(visual, "the copy", |visual| !copy_menu_clipboard(visual).is_empty());
    let text = copy_menu_clipboard(visual);
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines.len() == 4 && lines[0].starts_with("db.getCollection(\"") && lines[0].ends_with("\").insertMany(["), "{text}");
    assert!(lines[1].contains("Long(") && lines[1].contains("_id"), "{text}");
    assert!(lines[2].contains("name: null") || lines[2].contains("\"name\": null"), "{text}");

    // One column: that field only.
    mr_select(&app, visual, (0, name), (1, name));
    app.update(visual, |this, cx| this.copy_insert_many(this.active_id(), cx));
    wait_until(visual, "the copy of one column", |visual| copy_menu_clipboard(visual) != text);
    let text = copy_menu_clipboard(visual);
    assert!(text.contains("name") && !text.contains("_id") && !text.contains("Long("), "{text}");
}

/// What a cell menu of `kind` never has.
fn mc_cell_lacks(kind: ConnectionKind) -> Vec<&'static str> {
    use ConnectionKind::*;
    const EDITS: [&str; 5] = ["set-null", "bulk-edit", "generate", "clone", "delete"];
    let edits = !matches!(kind, Kafka | Redis | Nats);
    let keys = !matches!(kind, Cassandra | Elasticsearch | Kafka | Dynamodb | Mongodb | Redis | Nats);
    super::menu_custom::CustomMenu::Cell.spec().iter().map(|(id, _)| *id).filter(|id| (!edits && EDITS.contains(id)) || (!keys && *id == "related-rows") || (matches!(kind, Cassandra | Redis | Nats) && *id == "sort-database")).collect()
}

#[gpui::test]
fn the_cell_dialog_lists_what_the_menu_of_each_kind_can_have(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_ITEMS);
    let mut rig = mr_rig(cx, &db, "items");
    rig.visual.update(|_, cx| cx.set_reduce_motion(true));
    for kind in ConnectionKind::ALL {
        mr_as_kind(&mut rig, kind);
        mr_right_click(rig.visual, 1, MR_NAME);
        let shown = super::menu_custom::LAST_ENTRIES.with(|last| last.borrow().clone());
        mr_click(rig.visual, "menu-customize");
        let listed = mc_listed(rig.visual);
        assert!(shown.iter().all(|id| listed.contains(id)), "{kind:?}: {shown:?} are in the menu, the dialog lists {listed:?}");
        let lacks: Vec<_> = super::menu_custom::CustomMenu::Cell.spec().iter().map(|(id, _)| *id).filter(|id| !listed.contains(id)).collect();
        assert_eq!(lacks, mc_cell_lacks(kind), "{kind:?}");
        mr_click(rig.visual, "menu-custom-cancel");
    }
}

#[gpui::test]
fn the_connection_dialog_lists_what_the_menu_of_each_kind_can_have(cx: &mut TestAppContext) {
    cx.dispatcher.allow_parking();
    let (app, visual) = sidebar_test_app(cx);
    visual.update(|_, cx| cx.set_reduce_motion(true));
    visual.simulate_resize(gpui::size(gpui::px(1280.0), gpui::px(1000.0)));
    let id = crate::ui_fixture::POSTGRES_ID;
    app.update(visual, |this, _| {
        this.seed_connection_tree_scenario();
        this.navigator.collapse_all();
    });
    settle(visual);
    for kind in ConnectionKind::ALL {
        app.update(visual, |this, cx| {
            this.saved_connections.iter_mut().find(|saved| saved.matches_id(id)).unwrap().kind = kind;
            cx.notify();
        });
        settle(visual);
        let index = cd_row_of(&app, visual, id);
        right_click_row(visual, index);
        let shown = super::menu_custom::LAST_ENTRIES.with(|last| last.borrow().clone());
        mr_click(visual, "menu-customize");
        let listed = mc_listed(visual);
        assert!(shown.iter().all(|id| listed.contains(id)), "{kind:?}: {shown:?} are in the menu, the dialog lists {listed:?}");
        use ConnectionKind::*;
        for (entry, has) in [
            ("connect", true),
            ("backup", matches!(kind, Postgres | Mysql | Mariadb | Mongodb | Firebird)),
            ("accounts", matches!(kind, Postgres | Mysql | Mariadb)),
            ("redis-slowlog", kind == Redis),
            ("redis-pubsub", kind == Redis),
            ("nats-server", kind == Nats),
            ("nats-subscribe", kind == Nats),
            ("create-database", super::sidebar_names::kind_creates_databases(kind)),
            ("diagrams", super::results::diagram::named::kind_has_diagrams(kind)),
        ] {
            assert_eq!(listed.contains(&entry), has, "{kind:?} {entry}");
        }
        mr_click(visual, "menu-custom-cancel");
    }

    // Hidden on this connection's menu, it stays hidden, and the arrows step over what the list leaves out.
    app.update(visual, |this, cx| {
        this.saved_connections.iter_mut().find(|saved| saved.matches_id(id)).unwrap().kind = Redis;
        cx.notify();
    });
    use ConnectionKind::Redis;
    settle(visual);
    let index = cd_row_of(&app, visual, id);
    right_click_row(visual, index);
    mr_click(visual, "menu-customize");
    let listed = mc_listed(visual);
    let at = listed.iter().position(|id| *id == "redis-slowlog").unwrap();
    let scroll_to = mc_dialog(visual);
    scroll_to.update(visual, |dialog, cx| {
        let rows: Vec<usize> = dialog.listed();
        dialog.rows.shift(rows[at], rows[at - 1]);
        cx.notify();
    });
    settle(visual);
    let moved = mc_listed(visual);
    assert_eq!((moved[at - 1], moved[at]), ("redis-slowlog", listed[at - 1]));
}

#[gpui::test]
fn the_tab_menu_is_arranged_too(cx: &mut TestAppContext) {
    let db = SqliteDb::new(MR_ITEMS);
    let rig = mr_rig(cx, &db, "items");
    rig.visual.update(|_, cx| cx.set_reduce_motion(true));
    let app = rig.app.clone();
    let tab = rig.tab;
    let right_click = |visual: &mut gpui::VisualTestContext| {
        let at = tb_bounds(visual, tab).center();
        tb_right_click(visual, at);
    };
    right_click(rig.visual);
    mr_click(rig.visual, "menu-customize");
    assert_eq!(mc_listed(rig.visual).len(), super::menu_custom::CustomMenu::Tab.spec().len());
    assert!(!mr_shows(rig.visual, "menu-custom-scope"), "a tab menu has nothing of the connection's");
    mc_place(rig.visual, "titles", "menu-custom-place-hidden");
    mr_click(rig.visual, "menu-custom-save");
    app.read_with(rig.visual, |this, _| assert_eq!(this.settings.menus.tab.hidden, ["titles".to_owned()].into()));
    // The first entry is the next one now.
    right_click(rig.visual);
    rig.visual.simulate_keystrokes("down enter");
    settle(rig.visual);
    app.read_with(rig.visual, |this, _| assert!(!this.shell.tab_bar.compact_titles, "Shorten Tab Titles is not in the menu"));
}
