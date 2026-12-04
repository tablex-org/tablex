// Foreign-key navigation from a grid cell of a table-data tab (the PostgreSQL fixture's `orders`): the keys are prefetched with the
// result, the cell menu offers the row a key points at and the rows that point at the cell's row, and the click (or the shortcut) opens
// the target table with the key as its WHERE. Real right-clicks and menu clicks; the statements per dialect are proved in `fk_nav`.
// Fixture rows: row 0 has a NULL status, row 1 status `pending`, row 2 is `customer-002` / `active`.

use engine_driver_api::sql::{TableColumn, TableForeignKey, TableProperties};

fn fk_key(name: &str, table: &str, columns: &[&str], referenced_table: &str, referenced_columns: &[&str]) -> TableForeignKey {
    let list = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect::<Vec<_>>();
    TableForeignKey {
        name: name.into(),
        table: table.into(),
        columns: list(columns),
        referenced_table: referenced_table.into(),
        referenced_columns: list(referenced_columns),
        on_update: None,
        on_delete: None,
        definition: None,
    }
}

/// What the driver would report for `orders`, with these keys.
fn fk_props(foreign_keys: Vec<TableForeignKey>, references: Vec<TableForeignKey>) -> TableProperties {
    let column = |name: &str, data_type: &str| TableColumn { name: name.into(), data_type: data_type.into(), ..TableColumn::default() };
    TableProperties {
        columns: vec![column("id", "bigint"), column("name", "text"), column("status", "text")],
        foreign_keys: Some(foreign_keys),
        references: Some(references),
        ..TableProperties::default()
    }
}

/// The `orders` tab, its keys replaced by `props` (the prefetch has landed by then).
fn fk_app(
    cx: &mut TestAppContext,
    props: TableProperties,
) -> (gpui::Entity<AppRoot>, &mut gpui::VisualTestContext, u64) {
    let (app, visual, tab_id) = sql_table_app(cx);
    app.update(visual, |this, cx| {
        let panel = &mut this.workspace.runtime_mut(tab_id).unwrap().columns_panel;
        let key = panel.props.key.clone().expect("the keys were asked for when the result showed");
        assert!(panel.props.finish(&key, Ok(props)));
        this.notify_tab(tab_id, cx);
    });
    settle(visual);
    (app, visual, tab_id)
}

fn fk_right_click(visual: &mut gpui::VisualTestContext, row: usize, column: usize) {
    visual.update(|window, _| {
        window.activate_window();
        window.refresh();
    });
    visual.run_until_parked();
    let cell = visual.debug_bounds(&*format!("grid-body-cell-{row}-{column}").leak()).expect("a grid cell");
    visual.simulate_event(gpui::MouseDownEvent { button: MouseButton::Right, position: cell.center(), modifiers: Default::default(), click_count: 1, first_mouse: false });
    visual.run_until_parked();
}

fn fk_click(visual: &mut gpui::VisualTestContext, selector: &'static str) {
    let item = visual.debug_bounds(selector).unwrap_or_else(|| panic!("menu item {selector}"));
    visual.simulate_click(item.center(), Default::default());
    settle(visual);
}

fn fk_cell(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, row: usize, column: usize) -> Option<String> {
    app.read_with(visual, |this, _| this.active_grid().full_cell_text(CellPosition { row, column }))
}

/// `(collection, schema, WHERE)` of the active tab.
fn fk_active(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> (u64, String, Option<String>, String) {
    app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap();
        (tab.id, tab.collection.clone(), tab.schema.clone(), tab.table_where.clone())
    })
}

fn fk_tab_count(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> usize {
    app.read_with(visual, |this, _| this.workspace.tabs().len())
}

/// Down presses from the top of the cell menu to its first foreign-key entry: the entries of the Copy walk
/// (`copy_menu_open`), then Set NULL, Bulk Edit, Generate Value, Transpose and Clear Selection.
fn fk_downs(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> usize {
    app.read_with(visual, |this, _| {
        let tab_id = this.active_id();
        let database_sort = this.sql_table_sortable(tab_id);
        2 * usize::from(database_sort) + 3 + 3 + usize::from(this.pinning_available(tab_id) && !this.pinning_locked(tab_id)) + 1 + 5 + 1
    })
}

#[gpui::test]
fn the_keys_are_fetched_with_the_first_page_and_mark_their_columns(cx: &mut TestAppContext) {
    let (app, visual, tab_id) = sql_table_app(cx);
    app.read_with(visual, |this, _| {
        let props = &this.workspace.runtime(tab_id).unwrap().columns_panel.props;
        assert_eq!(props.status, crate::properties_model::LoadStatus::Loaded, "Properties was never opened");
        assert_eq!(props.fetches, 1, "one describe for the table");
        let columns = this.fk_columns(tab_id).expect("the fixture's `orders` has foreign keys");
        let mut names: Vec<&str> = columns.iter().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(names, ["country", "customer_id", "region_id"]);
    });
    // Rendering again asks for nothing more.
    settle(visual);
    app.read_with(visual, |this, _| assert_eq!(this.workspace.runtime(tab_id).unwrap().columns_panel.props.fetches, 1));
}

#[gpui::test]
fn open_referenced_row_opens_the_target_table_filtered_by_the_cell(cx: &mut TestAppContext) {
    let props = fk_props(vec![fk_key("orders_name_fk", "public.orders", &["name"], "public.customers", &["name"])], Vec::new());
    let (app, visual, tab_id) = fk_app(cx, props);
    let name = fk_cell(&app, visual, 2, 1).expect("a name");
    assert_eq!(name, "customer-002");
    let before = fk_tab_count(&app, visual);
    fk_right_click(visual, 2, 1);
    assert!(visual.debug_bounds("fk-show-referencing").is_none(), "no key points at `name`");
    fk_click(visual, "fk-open-referenced");
    assert_eq!(fk_tab_count(&app, visual), before + 1, "the target is another table: a new tab");
    let (id, collection, schema, filter) = fk_active(&app, visual);
    assert_ne!(id, tab_id);
    assert_eq!((collection.as_str(), schema.as_deref(), filter.as_str()), ("customers", Some("public"), "\"name\" = 'customer-002'"));
    // The WHERE is in the bar for the user to see, and the table ran with it.
    assert!(visual.debug_bounds("sql-where-field").is_some());
    assert_eq!(sql_table_rows(&app, visual), 1);
    // The tab that was left keeps its own state.
    app.read_with(visual, |this, _| {
        let source = this.workspace.tab(tab_id).unwrap();
        assert_eq!((source.collection.as_str(), source.table_where.as_str()), ("orders", ""));
    });
}

#[gpui::test]
fn show_referencing_rows_filters_the_other_table_by_this_rows_key(cx: &mut TestAppContext) {
    let props = fk_props(Vec::new(), vec![fk_key("lines_order_fk", "public.order_lines", &["id"], "public.orders", &["id"])]);
    let (app, visual, _) = fk_app(cx, props);
    fk_right_click(visual, 2, 0);
    assert!(visual.debug_bounds("fk-open-referenced").is_none(), "`id` is not a foreign key of orders");
    fk_click(visual, "fk-show-referencing");
    let (_, collection, schema, filter) = fk_active(&app, visual);
    assert_eq!((collection.as_str(), schema.as_deref(), filter.as_str()), ("order_lines", Some("public"), "\"id\" = 3"), "a bigint is written bare");
    assert_eq!(sql_table_rows(&app, visual), 1);
}

#[gpui::test]
fn several_keys_on_a_column_open_a_submenu_with_one_entry_per_key(cx: &mut TestAppContext) {
    let props = fk_props(
        vec![
            fk_key("orders_status_fk", "public.orders", &["status"], "public.statuses", &["name"]),
            fk_key("orders_state_fk", "public.orders", &["status"], "crm.states", &["name"]),
        ],
        Vec::new(),
    );
    let (app, visual, orders) = fk_app(cx, props);
    let labels = app.read_with(visual, |this, _| {
        let menu = this.fk_menu(this.active_id(), CellPosition { row: 2, column: 2 }).expect("two keys");
        assert!(menu.referencing.is_empty());
        menu.referenced.iter().map(|entry| entry.label.clone()).collect::<Vec<_>>()
    });
    assert_eq!(labels, ["public.statuses (name) via orders_status_fk", "crm.states (name) via orders_state_fk"]);
    let downs = fk_downs(&app, visual);
    for entry in 0..2 {
        app.update(visual, |this, cx| {
            this.workspace.activate_tab(orders);
            this.notify_chrome(cx);
        });
        settle(visual);
        fk_right_click(visual, 2, 2);
        assert!(visual.debug_bounds("fk-open-referenced").is_none(), "several keys: a submenu, not an item");
        copy_menu_keys(visual, "down", downs);
        // Into the submenu: the first entry is selected, then the next one.
        copy_menu_keys(visual, "right", 1);
        copy_menu_keys(visual, "down", entry);
        visual.simulate_keystrokes("enter");
        settle(visual);
        let (_, collection, schema, filter) = fk_active(&app, visual);
        let expected = [("statuses", "public"), ("states", "crm")][entry];
        assert_eq!((collection.as_str(), schema.as_deref(), filter.as_str()), (expected.0, Some(expected.1), "\"name\" = 'active'"), "entry {entry}");
    }
}

#[gpui::test]
fn a_composite_key_is_one_term_per_column_and_a_null_part_disables_the_item(cx: &mut TestAppContext) {
    let props = fk_props(vec![fk_key("orders_pair_fk", "public.orders", &["name", "status"], "public.pairs", &["name", "status"])], Vec::new());
    let (app, visual, tab_id) = fk_app(cx, props);
    fk_right_click(visual, 2, 1);
    fk_click(visual, "fk-open-referenced");
    let (_, collection, _, filter) = fk_active(&app, visual);
    assert_eq!((collection.as_str(), filter.as_str()), ("pairs", "\"name\" = 'customer-002' AND \"status\" = 'active'"));
    // Row 0 has no status: the key is NULL, the item is there but does nothing.
    app.update(visual, |this, cx| {
        this.workspace.activate_tab(tab_id);
        this.notify_chrome(cx);
    });
    settle(visual);
    app.read_with(visual, |this, _| {
        let menu = this.fk_menu(tab_id, CellPosition { row: 0, column: 1 }).unwrap();
        assert_eq!(menu.referenced[0].jump, Err(super::results::fk_nav::Blocked::NullKey));
    });
    let tabs = fk_tab_count(&app, visual);
    fk_right_click(visual, 0, 1);
    fk_click(visual, "fk-open-referenced");
    assert_eq!(fk_tab_count(&app, visual), tabs, "a disabled item opens nothing");
    assert_eq!(fk_active(&app, visual).0, tab_id);
}

#[gpui::test]
fn a_key_column_that_is_not_in_the_result_is_named_and_disables_the_item(cx: &mut TestAppContext) {
    let props = fk_props(vec![fk_key("orders_ghost_fk", "public.orders", &["name", "ghost"], "public.pairs", &["name", "ghost"])], Vec::new());
    let (app, visual, tab_id) = fk_app(cx, props);
    app.read_with(visual, |this, _| {
        let menu = this.fk_menu(tab_id, CellPosition { row: 2, column: 1 }).unwrap();
        assert_eq!(menu.referenced[0].jump, Err(super::results::fk_nav::Blocked::Missing("ghost".into())));
    });
    let tabs = fk_tab_count(&app, visual);
    fk_right_click(visual, 2, 1);
    fk_click(visual, "fk-open-referenced");
    assert_eq!(fk_tab_count(&app, visual), tabs);
}

#[gpui::test]
fn the_target_tab_is_reused_when_it_has_no_other_filter(cx: &mut TestAppContext) {
    // Both keys point back at `orders` itself.
    let props = fk_props(
        vec![
            fk_key("orders_name_fk", "public.orders", &["name"], "public.orders", &["name"]),
            fk_key("orders_id_fk", "public.orders", &["id"], "public.orders", &["id"]),
        ],
        Vec::new(),
    );
    let (app, visual, tab_id) = fk_app(cx, props);
    let tabs = fk_tab_count(&app, visual);
    // Unfiltered: the tab itself takes the filter.
    fk_right_click(visual, 2, 1);
    fk_click(visual, "fk-open-referenced");
    assert_eq!(fk_tab_count(&app, visual), tabs);
    assert_eq!(fk_active(&app, visual), (tab_id, "orders".into(), Some("public".into()), "\"name\" = 'customer-002'".into()));
    // The same filter again: the same tab.
    fk_right_click(visual, 0, 1);
    fk_click(visual, "fk-open-referenced");
    assert_eq!(fk_tab_count(&app, visual), tabs);
    assert_eq!(fk_active(&app, visual).0, tab_id);
    // Another filter: the user's stays in its tab, a new one opens.
    fk_right_click(visual, 0, 0);
    fk_click(visual, "fk-open-referenced");
    assert_eq!(fk_tab_count(&app, visual), tabs + 1);
    let (id, collection, _, filter) = fk_active(&app, visual);
    assert_ne!(id, tab_id);
    assert_eq!((collection.as_str(), filter.as_str()), ("orders", "\"id\" = 3"));
    app.read_with(visual, |this, _| assert_eq!(this.workspace.tab(tab_id).unwrap().table_where, "\"name\" = 'customer-002'"));
}

#[gpui::test]
fn staged_changes_keep_their_tab_and_the_target_opens_in_a_new_one(cx: &mut TestAppContext) {
    let props = fk_props(vec![fk_key("orders_name_fk", "public.orders", &["name"], "public.orders", &["name"])], Vec::new());
    let (app, visual, tab_id) = fk_app(cx, props);
    app.update(visual, |this, _| {
        this.workspace.runtime_mut(tab_id).unwrap().pending_deleted_rows.insert(5);
    });
    let tabs = fk_tab_count(&app, visual);
    fk_right_click(visual, 2, 1);
    fk_click(visual, "fk-open-referenced");
    assert_eq!(fk_tab_count(&app, visual), tabs + 1);
    let (id, _, _, filter) = fk_active(&app, visual);
    assert_ne!(id, tab_id);
    assert_eq!(filter, "\"name\" = 'customer-002'");
    app.read_with(visual, |this, _| {
        assert!(this.workspace.tab_has_staged_changes(tab_id), "the staged delete is still there");
        assert_eq!(this.workspace.tab(tab_id).unwrap().table_where, "");
    });
}

#[gpui::test]
fn the_shortcuts_follow_the_first_link_from_the_cursor_cell(cx: &mut TestAppContext) {
    let props = fk_props(
        vec![fk_key("orders_name_fk", "public.orders", &["name"], "public.customers", &["name"])],
        vec![fk_key("lines_order_fk", "public.order_lines", &["id"], "public.orders", &["id"])],
    );
    let (app, visual, _) = fk_app(cx, props);
    visual.update(|window, cx| {
        app.update(cx, |this, cx| {
            let tab_id = this.active_id();
            this.select_grid_cell(tab_id, CellPosition { row: 2, column: 1 });
            this.view_mut(tab_id).grid_focus(cx).focus(window, cx);
        });
    });
    settle(visual);
    visual.simulate_keystrokes("secondary-]");
    settle(visual);
    let (_, collection, _, filter) = fk_active(&app, visual);
    assert_eq!((collection.as_str(), filter.as_str()), ("customers", "\"name\" = 'customer-002'"));
    // Back on orders, the cursor on `id`: the rows that point at it.
    app.update(visual, |this, cx| {
        let orders = this.workspace.tabs().iter().find(|tab| tab.collection == "orders").unwrap().id;
        this.workspace.activate_tab(orders);
        this.select_grid_cell(orders, CellPosition { row: 2, column: 0 });
        this.notify_chrome(cx);
    });
    visual.update(|window, cx| {
        app.update(cx, |this, cx| {
            let tab_id = this.active_id();
            this.view_mut(tab_id).grid_focus(cx).focus(window, cx);
        });
    });
    settle(visual);
    visual.simulate_keystrokes("secondary-[");
    settle(visual);
    let (_, collection, _, filter) = fk_active(&app, visual);
    assert_eq!((collection.as_str(), filter.as_str()), ("order_lines", "\"id\" = 3"));
    // `name` has no key pointing at it: the shortcut does nothing.
    let tabs = fk_tab_count(&app, visual);
    app.update(visual, |this, cx| {
        let orders = this.workspace.tabs().iter().find(|tab| tab.collection == "orders").unwrap().id;
        this.workspace.activate_tab(orders);
        this.select_grid_cell(orders, CellPosition { row: 2, column: 1 });
        this.notify_chrome(cx);
    });
    visual.update(|window, cx| {
        app.update(cx, |this, cx| {
            let tab_id = this.active_id();
            this.view_mut(tab_id).grid_focus(cx).focus(window, cx);
        });
    });
    settle(visual);
    visual.simulate_keystrokes("secondary-[");
    settle(visual);
    assert_eq!(fk_tab_count(&app, visual), tabs);
}

#[gpui::test]
fn a_result_that_is_not_a_table_tab_has_no_foreign_key_items(cx: &mut TestAppContext) {
    let props = fk_props(vec![fk_key("orders_name_fk", "public.orders", &["name"], "public.customers", &["name"])], Vec::new());
    let (app, visual, tab_id) = fk_app(cx, props);
    app.update(visual, |this, _| {
        this.workspace.tab_mut(tab_id).unwrap().query_mode = None;
    });
    app.read_with(visual, |this, _| {
        assert!(this.fk_menu(tab_id, CellPosition { row: 2, column: 1 }).is_none());
        assert!(this.fk_columns(tab_id).is_none());
    });
}

#[gpui::test]
fn while_the_keys_load_the_menu_says_so_and_a_failed_describe_disables_both_items(cx: &mut TestAppContext) {
    let (app, visual, tab_id) = sql_table_app(cx);
    let cell = CellPosition { row: 2, column: 1 };
    app.update(visual, |this, _| {
        let props = &mut this.workspace.runtime_mut(tab_id).unwrap().columns_panel.props;
        props.data = None;
        props.status = crate::properties_model::LoadStatus::Loading;
    });
    app.read_with(visual, |this, _| {
        let menu = this.fk_menu(tab_id, cell).unwrap();
        assert_eq!(menu.referenced.len() + menu.referencing.len(), 1);
        assert_eq!(menu.referenced[0].jump, Err(super::results::fk_nav::Blocked::Loading));
    });
    app.update(visual, |this, _| {
        this.workspace.runtime_mut(tab_id).unwrap().columns_panel.props.status = crate::properties_model::LoadStatus::Failed("permission denied".into());
    });
    app.read_with(visual, |this, _| {
        let menu = this.fk_menu(tab_id, cell).unwrap();
        for entries in [&menu.referenced, &menu.referencing] {
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].jump, Err(super::results::fk_nav::Blocked::Failed("permission denied".into())));
        }
    });
}
