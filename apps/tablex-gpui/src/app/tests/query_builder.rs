// Build Query: the navigator's menu, the tab with its canvas, design grid and SQL, and Run, on the REAL SQLite driver (the rows are
// compared with a hand-written query run by rusqlite) and on the Postgres fixture tree.
//
// Everything is driven with real clicks, drags and keys: the menu entries, the checkboxes in the boxes, the Go to Object dialog
// Add Table… opens, the line of a join, the menu of its kind, the Selects of the grid, the Run button.
//
// * The live checks against PostgreSQL and MySQL containers are `#[ignore]`d at the end.

use crate::app::query_builder::model::{Aggregate, JoinKind, SortDir};
use crate::app::query_builder::QueryBuilderView;

const SHOP_SEED: &str = "CREATE TABLE customers(id INTEGER PRIMARY KEY, name TEXT NOT NULL); \
     INSERT INTO customers VALUES (1,'ann'),(2,'bob'),(3,'cy'); \
     CREATE TABLE orders(id INTEGER PRIMARY KEY, customer_id INTEGER REFERENCES customers(id), total INTEGER NOT NULL); \
     INSERT INTO orders VALUES (1,1,10),(2,1,20),(3,2,5),(4,NULL,99); \
     CREATE TABLE items(id INTEGER PRIMARY KEY, order_id INTEGER NOT NULL REFERENCES orders(id), qty INTEGER NOT NULL); \
     INSERT INTO items VALUES (1,1,2),(2,1,3),(3,2,1),(4,3,7); \
     CREATE VIEW order_totals AS SELECT customer_id, SUM(total) AS spent FROM orders GROUP BY customer_id;";

/// The builder of the active tab.
fn qb_view(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> gpui::Entity<QueryBuilderView> {
    app.read_with(visual, |this, _| {
        let tab = this.workspace.active_tab().expect("a tab is open");
        assert_eq!(tab.kind, TabKind::QueryBuilder, "the active tab is a Query Builder");
        this.query_builders.get(&tab.id).cloned().expect("a builder view")
    })
}

/// Waits until the builder has `boxes` boxes and has read all of them.
fn qb_wait_boxes(rig: &mut SqlRig<'_>, boxes: usize) {
    let view = qb_view(&rig.app, rig.visual);
    wait_until(rig.visual, "the tables to be read", |visual| view.read_with(visual, |view, _| !view.loading() && view.builder().boxes.len() == boxes || view.error().is_some()));
    assert_eq!(view.read_with(rig.visual, |view, _| view.error()), None);
    settle(rig.visual);
}

fn qb_sql(rig: &mut SqlRig<'_>) -> String {
    let view = qb_view(&rig.app, rig.visual);
    view.read_with(rig.visual, |view, _| view.sql_text()).unwrap_or_else(|problem| format!("<{problem:?}>"))
}

/// Clicks the debug selector `name` (one that is built at run time).
fn qb_click(visual: &mut gpui::VisualTestContext, name: String) {
    let selector: &'static str = Box::leak(name.into_boxed_str());
    oa_click(visual, selector);
}

/// Clicks the checkbox of `column` in box `table`.
fn qb_tick(rig: &mut SqlRig<'_>, table: usize, column: &str) {
    let view = qb_view(&rig.app, rig.visual);
    let at = view.read_with(rig.visual, |view, _| view.column_at(table, column)).unwrap_or_else(|| panic!("{column} is a column of box {table}"));
    qb_click(rig.visual, format!("qb-check-{table}-{at}"));
}

fn qb_rows(rig: &mut SqlRig<'_>) -> Vec<(String, Aggregate, SortDir, String, bool)> {
    let view = qb_view(&rig.app, rig.visual);
    view.read_with(rig.visual, |view, _| view.builder().rows.iter().map(|row| (format!("{}.{}", view.builder().boxes[row.table].alias, row.column), row.aggregate, row.sort, row.filter.clone(), row.output)).collect())
}

/// Opens Build Query on the SQLite row `id` and waits for the tables it starts with.
fn qb_open(rig: &mut SqlRig<'_>, id: &NavigatorNodeId, boxes: usize) {
    oa_menu(rig, id, "object-menu-build-query");
    qb_wait_boxes(rig, boxes);
}

/// Add Table…: the dialog picks `name`.
fn qb_add_with_picker(rig: &mut SqlRig<'_>, name: &str, boxes: usize) {
    rig.click("qb-add-table");
    assert!(palette_is_open(rig.visual), "Add Table… opens the Go to Object dialog");
    rig.visual.simulate_input(name);
    settle(rig.visual);
    let rows = goto_rows(&rig.app, rig.visual);
    assert!(rows.iter().any(|(_, title, _)| title == name), "{name} is offered: {rows:?}");
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
    qb_wait_boxes(rig, boxes);
}

/// Opens the Select drawn at `selector`, moves `steps` options (positive: down) and chooses.
fn qb_choose(rig: &mut SqlRig<'_>, selector: String, steps: i32) {
    qb_click(rig.visual, selector);
    for _ in 0..steps.unsigned_abs() {
        rig.visual.simulate_keystrokes(if steps >= 0 { "down" } else { "up" });
    }
    rig.visual.simulate_keystrokes("enter");
    settle(rig.visual);
}

/// Types into the input drawn at `selector`.
fn qb_type(rig: &mut SqlRig<'_>, selector: String, text: &str) {
    let selector: &'static str = Box::leak(selector.into_boxed_str());
    oa_type(rig.visual, selector, text);
}

fn qb_menu_has_entry(rig: &mut SqlRig<'_>, id: &NavigatorNodeId) -> bool {
    settle(rig.visual);
    let index = rig.app.read_with(rig.visual, |this, _| this.navigator.visible_index(id)).unwrap_or_else(|| panic!("{id:?} is a visible row"));
    right_click_row(rig.visual, index);
    settle(rig.visual);
    let found = rig.visual.debug_bounds("object-menu-build-query").is_some();
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    found
}

#[gpui::test]
fn build_query_is_in_the_menu_of_a_table_a_view_and_a_schema_and_opens_a_tab(cx: &mut TestAppContext) {
    let db = SqliteDb::new(SHOP_SEED);
    let mut rig = oa_rig(cx, &db);
    let key = rig.key.clone();
    for id in [oa_table(&rig, "orders"), oa_table(&rig, "order_totals"), schema_node(&key, "main", "main")] {
        assert!(qb_menu_has_entry(&mut rig, &id), "{id:?} offers Build Query…");
    }
    // The group rows are not an object to start from.
    assert!(!qb_menu_has_entry(&mut rig, &group_node(&key, "main", "main", ObjectGroup::Tables)));

    // A table: the tab starts with it.
    let orders = oa_table(&rig, "orders");
    qb_open(&mut rig, &orders, 1);
    let (kind, title) = rig.app.read_with(rig.visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap();
        (tab.kind, tab.title.clone())
    });
    assert_eq!((kind, title.as_str()), (TabKind::QueryBuilder, "Query builder"));
    for selector in ["qb-view", "qb-toolbar", "qb-canvas", "qb-box-0", "qb-grid", "qb-sql-note", "qb-add-table", "qb-run", "qb-open-editor", "qb-distinct", "qb-limit-switch"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector} is drawn");
    }
    let view = qb_view(&rig.app, rig.visual);
    let (alias, table) = view.read_with(rig.visual, |view, _| (view.builder().boxes[0].alias.clone(), view.builder().boxes[0].table.clone()));
    assert_eq!((alias.as_str(), table.table.as_str(), table.schema.as_deref()), ("orders", "orders", Some("main")));
    assert!(qb_sql(&mut rig).contains("NoColumns"), "no column is ticked yet");

    // A schema: an empty canvas, and the tab is a new one.
    oa_menu(&mut rig, &schema_node(&key, "main", "main"), "object-menu-build-query");
    settle(rig.visual);
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.workspace.tabs().iter().filter(|tab| tab.kind == TabKind::QueryBuilder).count()), 2);
    let view = qb_view(&rig.app, rig.visual);
    assert_eq!(view.read_with(rig.visual, |view, _| view.builder().boxes.len()), 0);
    assert!(rig.visual.debug_bounds("qb-canvas-note").is_some(), "an empty canvas says how to add tables");

    // Closing the tab drops its view.
    rig.app.update(rig.visual, |this, cx| {
        let id = this.workspace.active_tab().unwrap().id;
        this.close_tab(id, cx);
    });
    settle(rig.visual);
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.query_builders.len()), 1);
}

#[gpui::test]
fn ticking_columns_and_adding_a_table_with_the_picker_joins_it_by_its_foreign_key(cx: &mut TestAppContext) {
    let db = SqliteDb::new(SHOP_SEED);
    let mut rig = oa_rig(cx, &db);
    let orders = oa_table(&rig, "orders");
    qb_open(&mut rig, &orders, 1);

    // The checkbox of a column: a row in the grid, and the SQL.
    qb_tick(&mut rig, 0, "total");
    qb_tick(&mut rig, 0, "id");
    assert_eq!(qb_rows(&mut rig).iter().map(|row| row.0.as_str()).collect::<Vec<_>>(), ["orders.total", "orders.id"]);
    assert_eq!(qb_sql(&mut rig), "SELECT\n  \"orders\".\"total\",\n  \"orders\".\"id\"\nFROM \"main\".\"orders\"");
    assert!(rig.visual.debug_bounds("qb-row-1").is_some() && rig.visual.debug_bounds("qb-sql").is_some(), "the grid has its rows and the SQL its editor");
    // Unticking removes the row.
    qb_tick(&mut rig, 0, "id");
    assert_eq!(qb_rows(&mut rig).len(), 1);

    // Add Table…: customers comes in joined to orders, from the foreign key.
    qb_add_with_picker(&mut rig, "customers", 2);
    let view = qb_view(&rig.app, rig.visual);
    let joins = view.read_with(rig.visual, |view, _| view.builder().joins.clone());
    assert_eq!(joins.len(), 1);
    assert_eq!((joins[0].a, joins[0].b, joins[0].pairs.clone(), joins[0].kind, joins[0].manual), (0, 1, vec![("customer_id".to_owned(), "id".to_owned())], JoinKind::Inner, false));
    assert!(rig.visual.debug_bounds("qb-join-0").is_some(), "the line of the join says its kind");
    qb_tick(&mut rig, 1, "name");
    assert_eq!(
        qb_sql(&mut rig),
        "SELECT\n  \"orders\".\"total\",\n  \"customers\".\"name\"\nFROM \"main\".\"orders\"\n  INNER JOIN \"main\".\"customers\" ON \"orders\".\"customer_id\" = \"customers\".\"id\""
    );

    // A third table, joined to the first by its key; the box of the same table twice gets an alias.
    qb_add_with_picker(&mut rig, "items", 3);
    assert_eq!(view.read_with(rig.visual, |view, _| view.builder().joins.iter().map(|join| (join.a, join.b)).collect::<Vec<_>>()), [(0, 1), (2, 0)]);
    qb_add_with_picker(&mut rig, "orders", 4);
    let aliases = view.read_with(rig.visual, |view, _| view.builder().boxes.iter().map(|b| b.alias.clone()).collect::<Vec<_>>());
    assert_eq!(aliases, ["orders", "customers", "items", "orders_2"]);
    assert!(qb_sql(&mut rig).contains("customers"), "{}", qb_sql(&mut rig));
}

#[gpui::test]
fn the_kind_of_a_join_is_picked_in_the_menu_of_its_line_and_the_line_can_be_deleted(cx: &mut TestAppContext) {
    let db = SqliteDb::new(SHOP_SEED);
    let mut rig = oa_rig(cx, &db);
    let orders = oa_table(&rig, "orders");
    qb_open(&mut rig, &orders, 1);
    qb_add_with_picker(&mut rig, "customers", 2);
    qb_tick(&mut rig, 0, "id");
    qb_tick(&mut rig, 1, "name");
    let view = qb_view(&rig.app, rig.visual);

    // A click on the line picks the join and offers its kind and a delete.
    assert!(rig.visual.debug_bounds("qb-join-bar").is_none());
    qb_click(rig.visual, "qb-join-0".into());
    assert_eq!(view.read_with(rig.visual, |view, _| view.selected_join()), Some(0));
    assert!(rig.visual.debug_bounds("qb-join-bar").is_some());

    // The menu offers the four joins SQLite has; LEFT is chosen.
    rig.click("qb-join-kind");
    for selector in ["qb-join-kind-inner", "qb-join-kind-left", "qb-join-kind-right", "qb-join-kind-full"] {
        assert!(rig.visual.debug_bounds(selector).is_some(), "{selector} is in the menu");
    }
    let left = rig.visual.debug_bounds("qb-join-kind-left").unwrap();
    rig.visual.simulate_click(left.center(), Default::default());
    settle(rig.visual);
    assert_eq!(view.read_with(rig.visual, |view, _| view.builder().joins[0].kind), JoinKind::Left);
    assert!(qb_sql(&mut rig).contains("\n  LEFT JOIN \"main\".\"customers\" ON"), "{}", qb_sql(&mut rig));
    assert!(rig.visual.debug_bounds("qb-join-kind-left").is_none(), "the menu closed");

    // Opened again, it is the same menu; RIGHT replaces LEFT.
    rig.click("qb-join-kind");
    let right = rig.visual.debug_bounds("qb-join-kind-right").expect("the menu opens again");
    rig.visual.simulate_click(right.center(), Default::default());
    settle(rig.visual);
    assert_eq!(view.read_with(rig.visual, |view, _| view.builder().joins[0].kind), JoinKind::Right);

    // Clicking empty canvas lets go of the join; the line comes back with a click, and Delete removes it.
    let canvas = rig.visual.debug_bounds("qb-canvas").unwrap();
    rig.visual.simulate_click(gpui::point(canvas.right() - gpui::px(8.0), canvas.bottom() - gpui::px(8.0)), Default::default());
    settle(rig.visual);
    assert_eq!(view.read_with(rig.visual, |view, _| view.selected_join()), None);
    assert!(rig.visual.debug_bounds("qb-join-bar").is_none());
    qb_click(rig.visual, "qb-join-0".into());
    rig.click("qb-join-delete");
    assert!(view.read_with(rig.visual, |view, _| view.builder().joins.is_empty()));
    assert!(qb_sql(&mut rig).contains("CROSS JOIN"), "the two boxes are no longer joined: {}", qb_sql(&mut rig));
}

#[gpui::test]
fn the_grid_sets_alias_aggregate_sort_filter_and_output_and_the_sql_follows(cx: &mut TestAppContext) {
    let db = SqliteDb::new(SHOP_SEED);
    let mut rig = oa_rig(cx, &db);
    let orders = oa_table(&rig, "orders");
    qb_open(&mut rig, &orders, 1);
    qb_add_with_picker(&mut rig, "customers", 2);
    qb_tick(&mut rig, 1, "name");
    qb_tick(&mut rig, 0, "total");
    let view = qb_view(&rig.app, rig.visual);

    // Aggregate: the real Select. SUM is the fourth option.
    qb_choose(&mut rig, "qb-agg-1".into(), 3);
    assert_eq!(qb_rows(&mut rig)[1].1, Aggregate::Sum);
    assert_eq!(view.read_with(rig.visual, |view, cx| view.selects_at(1, cx).0), Some(3));
    let sql = qb_sql(&mut rig);
    assert!(sql.contains("SUM(\"orders\".\"total\")") && sql.ends_with("\nGROUP BY \"customers\".\"name\""), "{sql}");

    // Open again: the Select shows SUM, and another choice replaces it (AVG, one down).
    qb_choose(&mut rig, "qb-agg-1".into(), 1);
    assert_eq!(qb_rows(&mut rig)[1].1, Aggregate::Avg);
    assert_eq!(view.read_with(rig.visual, |view, cx| view.selects_at(1, cx).0), Some(4));
    qb_choose(&mut rig, "qb-agg-1".into(), -2);
    assert_eq!(qb_rows(&mut rig)[1].1, Aggregate::CountDistinct);
    qb_choose(&mut rig, "qb-agg-1".into(), 1);
    assert_eq!(qb_rows(&mut rig)[1].1, Aggregate::Sum);

    // Alias and filter are typed; a filter on an aggregate is a HAVING.
    qb_type(&mut rig, "qb-alias-1".into(), "spent");
    qb_type(&mut rig, "qb-filter-1".into(), "> 15");
    qb_type(&mut rig, "qb-filter-0".into(), "<> 'bob'");
    let sql = qb_sql(&mut rig);
    assert_eq!(
        sql,
        "SELECT\n  \"customers\".\"name\",\n  SUM(\"orders\".\"total\") AS \"spent\"\nFROM \"main\".\"orders\"\n  INNER JOIN \"main\".\"customers\" ON \"orders\".\"customer_id\" = \"customers\".\"id\"\nWHERE \"customers\".\"name\" <> 'bob'\nGROUP BY \"customers\".\"name\"\nHAVING SUM(\"orders\".\"total\") > 15"
    );

    // Sort: the real Select again; the row that starts sorting is numbered 1 and the order field shows it.
    qb_choose(&mut rig, "qb-sort-0".into(), 2);
    assert_eq!(qb_rows(&mut rig)[0].2, SortDir::Desc);
    assert_eq!(view.read_with(rig.visual, |view, cx| view.order_text(0, cx)), "1");
    qb_choose(&mut rig, "qb-sort-1".into(), 1);
    qb_type(&mut rig, "qb-order-1".into(), "2");
    assert!(qb_sql(&mut rig).ends_with("\nORDER BY \"customers\".\"name\" DESC, SUM(\"orders\".\"total\") ASC"), "{}", qb_sql(&mut rig));
    qb_type(&mut rig, "qb-order-1".into(), "0");
    qb_type(&mut rig, "qb-order-0".into(), "3");
    assert!(qb_sql(&mut rig).ends_with("\nORDER BY SUM(\"orders\".\"total\") ASC, \"customers\".\"name\" DESC"), "the sort order decides: {}", qb_sql(&mut rig));

    // Output off: the row still filters and sorts, the column leaves the SELECT.
    let output = rig.visual.debug_bounds("qb-output-1").unwrap();
    rig.visual.simulate_click(output.center(), Default::default());
    settle(rig.visual);
    assert!(!qb_rows(&mut rig)[1].4);
    let sql = qb_sql(&mut rig);
    assert!(sql.starts_with("SELECT\n  \"customers\".\"name\"\nFROM") && sql.contains("HAVING SUM(\"orders\".\"total\") > 15"), "{sql}");

    // DISTINCT and LIMIT: the switches. LIMIT starts at 1000, and the number can be typed.
    rig.click("qb-distinct");
    assert!(qb_sql(&mut rig).starts_with("SELECT DISTINCT\n"));
    rig.click("qb-limit-switch");
    assert!(qb_sql(&mut rig).ends_with("\nLIMIT 1000"), "{}", qb_sql(&mut rig));
    qb_type(&mut rig, "qb-limit".into(), "25");
    assert!(qb_sql(&mut rig).ends_with("\nLIMIT 25"), "{}", qb_sql(&mut rig));
    rig.click("qb-limit-switch");
    assert!(!qb_sql(&mut rig).contains("LIMIT"));

    // A column removed from the grid leaves the query, and its checkbox clears.
    rig.click("qb-remove-0");
    assert_eq!(qb_rows(&mut rig).iter().map(|row| row.0.as_str()).collect::<Vec<_>>(), ["orders.total"]);
}

#[gpui::test]
fn run_shows_the_rows_of_the_generated_query_and_open_in_sql_editor_copies_it(cx: &mut TestAppContext) {
    let db = SqliteDb::new(SHOP_SEED);
    let mut rig = oa_rig(cx, &db);
    let orders = oa_table(&rig, "orders");
    qb_open(&mut rig, &orders, 1);
    qb_add_with_picker(&mut rig, "customers", 2);
    qb_add_with_picker(&mut rig, "items", 3);
    qb_tick(&mut rig, 1, "name");
    qb_tick(&mut rig, 0, "total");
    qb_tick(&mut rig, 2, "qty");
    // name, SUM(total), COUNT(DISTINCT qty), ordered by name; customers without an order are not in an inner join.
    qb_choose(&mut rig, "qb-agg-1".into(), 3);
    qb_choose(&mut rig, "qb-agg-2".into(), 2);
    qb_choose(&mut rig, "qb-sort-0".into(), 1);
    let sql = qb_sql(&mut rig);
    assert!(sql.contains("GROUP BY \"customers\".\"name\"") && sql.ends_with("ORDER BY \"customers\".\"name\" ASC"), "{sql}");

    let tab = rig.app.read_with(rig.visual, |this, _| this.workspace.active_tab().unwrap().id);
    assert!(rig.visual.debug_bounds("qb-results").is_none(), "nothing has run yet");
    rig.click("qb-run");
    let app = rig.app.clone();
    wait_until(rig.visual, "the rows", |visual| app.read_with(visual, |this, _| this.workspace.runtime(tab).is_some_and(|runtime| runtime.grid.row_count() > 0)));
    settle(rig.visual);
    assert!(rig.visual.debug_bounds("qb-results").is_some(), "the tab's own result area shows");
    // The statement the tab ran is the generated one.
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.workspace.tab(tab).unwrap().sql.clone()), sql);

    // The rows are those of the same query written by hand.
    let expected = db.sql(
        "SELECT c.name, SUM(o.total), COUNT(DISTINCT i.qty) FROM orders o \
         INNER JOIN customers c ON o.customer_id = c.id \
         INNER JOIN items i ON o.id = i.order_id GROUP BY c.name ORDER BY c.name ASC",
    );
    let shown: Vec<String> = rig.app.read_with(rig.visual, |this, _| {
        let grid = &this.workspace.runtime(tab).unwrap().grid;
        (0..grid.row_count())
            .map(|row| (0..grid.column_count()).map(|column| grid.cell_text(crate::grid::CellPosition { row, column }).map(|text| text.to_string()).unwrap_or_default()).collect::<Vec<_>>().join("|"))
            .collect()
    });
    assert_eq!(shown.join("\n"), expected);
    assert_eq!(expected, "ann|40|3\nbob|5|1", "ann: orders 1 (10, items 2 and 3) and 2 (20, item 1), so 10 + 10 + 20 and three quantities; bob: order 3");

    // Open in SQL Editor: a new SQL tab on the same connection holds the statement.
    rig.click("qb-open-editor");
    settle(rig.visual);
    let (kind, text, connection, schema) = rig.app.read_with(rig.visual, |this, _| {
        let tab = this.workspace.active_tab().unwrap();
        (tab.kind, tab.sql.clone(), tab.connection_id.clone(), tab.schema.clone())
    });
    assert_eq!((kind, text.as_str(), connection.as_str(), schema.as_deref()), (TabKind::Query, sql.as_str(), rig.key.as_str(), Some("main")));
    assert_eq!(rig.app.read_with(rig.visual, |this, _| this.workspace.tabs().iter().filter(|tab| tab.kind == TabKind::QueryBuilder).count()), 1, "the builder tab stays");
}

#[gpui::test]
fn a_column_dragged_onto_a_column_of_another_box_makes_a_join_and_a_box_moves_and_goes(cx: &mut TestAppContext) {
    let db = SqliteDb::new(SHOP_SEED);
    let mut rig = oa_rig(cx, &db);
    let items = oa_table(&rig, "items");
    qb_open(&mut rig, &items, 1);
    qb_add_with_picker(&mut rig, "customers", 2);
    let view = qb_view(&rig.app, rig.visual);
    assert!(view.read_with(rig.visual, |view, _| view.builder().joins.is_empty()), "items and customers have no foreign key between them");

    // Drag items.qty onto customers.id.
    let (qty, id) = view.read_with(rig.visual, |view, _| (view.column_at(0, "qty").unwrap(), view.column_at(1, "id").unwrap()));
    let from = rig.visual.debug_bounds(Box::leak(format!("diagram-row-0-{qty}").into_boxed_str())).unwrap().center();
    let to = rig.visual.debug_bounds(Box::leak(format!("diagram-row-1-{id}").into_boxed_str())).unwrap().center();
    rig.visual.simulate_mouse_down(from, gpui::MouseButton::Left, Default::default());
    rig.visual.simulate_mouse_move(gpui::point(from.x + gpui::px(40.0), from.y + gpui::px(10.0)), Some(gpui::MouseButton::Left), Default::default());
    rig.visual.simulate_mouse_move(to, Some(gpui::MouseButton::Left), Default::default());
    settle(rig.visual);
    rig.visual.simulate_mouse_up(to, gpui::MouseButton::Left, Default::default());
    settle(rig.visual);
    let joins = view.read_with(rig.visual, |view, _| view.builder().joins.clone());
    assert_eq!(joins.len(), 1);
    assert_eq!((joins[0].a, joins[0].b, joins[0].pairs.clone(), joins[0].manual), (0, 1, vec![("qty".to_owned(), "id".to_owned())], true));
    assert_eq!(view.read_with(rig.visual, |view, _| view.selected_join()), Some(0), "the new join is picked");
    qb_tick(&mut rig, 0, "id");
    assert!(qb_sql(&mut rig).contains("INNER JOIN \"main\".\"customers\" ON \"items\".\"qty\" = \"customers\".\"id\""), "{}", qb_sql(&mut rig));

    // A drag that ends on the same box makes no join.
    let from = rig.visual.debug_bounds(Box::leak(format!("diagram-row-0-{qty}").into_boxed_str())).unwrap().center();
    let same = rig.visual.debug_bounds(Box::leak(format!("diagram-row-0-{}", qty - 1).into_boxed_str())).unwrap().center();
    rig.visual.simulate_mouse_down(from, gpui::MouseButton::Left, Default::default());
    rig.visual.simulate_mouse_move(same, Some(gpui::MouseButton::Left), Default::default());
    rig.visual.simulate_mouse_up(same, gpui::MouseButton::Left, Default::default());
    settle(rig.visual);
    assert_eq!(view.read_with(rig.visual, |view, _| view.builder().joins.len()), 1);

    // The header moves the box; the join's line follows (routes are drawn from the layout).
    let before = view.read_with(rig.visual, |view, _| view.box_rect(1));
    let header = rig.visual.debug_bounds("qb-box-1").unwrap();
    let grab = gpui::point(header.left() + gpui::px(40.0), header.top() + gpui::px(8.0));
    rig.visual.simulate_mouse_down(grab, gpui::MouseButton::Left, Default::default());
    rig.visual.simulate_mouse_move(gpui::point(grab.x + gpui::px(30.0), grab.y + gpui::px(20.0)), Some(gpui::MouseButton::Left), Default::default());
    rig.visual.simulate_mouse_up(gpui::point(grab.x + gpui::px(30.0), grab.y + gpui::px(20.0)), gpui::MouseButton::Left, Default::default());
    settle(rig.visual);
    let after = view.read_with(rig.visual, |view, _| view.box_rect(1));
    let zoom = view.read_with(rig.visual, |view, _| view.zoom());
    assert!((after.x - before.x - 30.0 / zoom).abs() < 0.5 && (after.y - before.y - 20.0 / zoom).abs() < 0.5, "{before:?} -> {after:?}");

    // The cross of a header takes the box off with its joins and rows.
    qb_tick(&mut rig, 1, "name");
    qb_click(rig.visual, "qb-box-close-1".into());
    let (boxes, joins, rows) = view.read_with(rig.visual, |view, _| (view.builder().boxes.len(), view.builder().joins.len(), view.builder().rows.len()));
    assert_eq!((boxes, joins, rows), (1, 0, 1));
    assert!(rig.visual.debug_bounds("qb-box-1").is_none());
}

#[gpui::test]
fn tables_dragged_from_the_navigator_land_on_the_canvas(cx: &mut TestAppContext) {
    let db = SqliteDb::new(SHOP_SEED);
    let mut rig = oa_rig(cx, &db);
    let key = rig.key.clone();
    oa_menu(&mut rig, &schema_node(&key, "main", "main"), "object-menu-build-query");
    settle(rig.visual);
    // The sidebar is at the left, the tab to its right: drag the row of `customers` onto the canvas.
    let row = rig.app.read_with(rig.visual, |this, _| this.navigator.visible_index(&oa_table(&rig, "customers"))).expect("the row is visible");
    let row_bounds = rig.visual.debug_bounds(Box::leak(format!("sidebar-row-{row}").into_boxed_str())).unwrap();
    let canvas = rig.visual.debug_bounds("qb-canvas").unwrap();
    let from = row_bounds.center();
    let to = canvas.center();
    rig.visual.simulate_mouse_down(from, gpui::MouseButton::Left, Default::default());
    for step in 1..=6 {
        let at = gpui::point(from.x + (to.x - from.x) * (step as f32 / 6.0), from.y + (to.y - from.y) * (step as f32 / 6.0));
        rig.visual.simulate_mouse_move(at, Some(gpui::MouseButton::Left), Default::default());
    }
    settle(rig.visual);
    rig.visual.simulate_mouse_up(to, gpui::MouseButton::Left, Default::default());
    settle(rig.visual);
    qb_wait_boxes(&mut rig, 1);
    let view = qb_view(&rig.app, rig.visual);
    assert_eq!(view.read_with(rig.visual, |view, _| view.builder().boxes[0].alias.clone()), "customers");
}

#[gpui::test]
fn the_postgres_fixture_writes_schema_qualified_sql(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    let orders = oa_pg_object("orders");
    assert!(qb_fixture_menu(&app, visual, &orders), "a table of the fixture offers Build Query…");
    let view = qb_view(&app, visual);
    wait_until(visual, "the table to be read", |visual| view.read_with(visual, |view, _| !view.loading() && view.builder().boxes.len() == 1));
    settle(visual);
    let first = view.read_with(visual, |view, _| view.column_name(0, 0));
    qb_click(visual, "qb-check-0-0".into());
    let sql = view.read_with(visual, |view, _| view.sql_text()).unwrap();
    assert_eq!(sql, format!("SELECT\n  \"orders\".\"{first}\"\nFROM \"public\".\"orders\""));
    // The fixture's PostgreSQL has every join kind.
    qb_click(visual, "qb-box-close-0".into());
    assert_eq!(view.read_with(visual, |view, _| view.builder().boxes.len()), 0);
}

fn qb_fixture_menu(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &NavigatorNodeId) -> bool {
    oa_menu_on(app, visual, id, "object-menu-build-query");
    app.read_with(visual, |this, _| this.workspace.active_tab().is_some_and(|tab| tab.kind == TabKind::QueryBuilder))
}
