// Quick structure preview: the card of a table's columns, shown by hovering its row and by Space, over the Postgres fixture (it describes
// tables itself) and over the real SQLite driver (a describe that goes to a driver's session, is cached, and is dropped with the card).

use crate::app::quick_preview::QuickPreviewCard;

fn qp_card(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> Option<gpui::Entity<QuickPreviewCard>> {
    app.read_with(visual, |this, _| this.quick_preview_pinned())
}

fn qp_columns(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> Option<Vec<String>> {
    let card = qp_card(app, visual)?;
    card.read_with(visual, |card, _| card.columns_for_test())
}

fn qp_reads(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext) -> usize {
    app.read_with(visual, |this, _| this.quick_preview_reads())
}

fn qp_row_bounds(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &NavigatorNodeId) -> gpui::Bounds<gpui::Pixels> {
    let index = app.read_with(visual, |this, _| this.navigator.visible_index(id)).expect("a visible row");
    visual.debug_bounds(d3_sel(format!("sidebar-row-{index}"))).expect("the row is drawn")
}

fn qp_click(app: &gpui::Entity<AppRoot>, visual: &mut gpui::VisualTestContext, id: &NavigatorNodeId) {
    settle(visual);
    let row = qp_row_bounds(app, visual, id);
    visual.simulate_click(row.center(), Default::default());
    settle(visual);
}

#[gpui::test]
fn hovering_a_table_row_shows_its_columns_and_leaving_it_hides_the_card(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    let orders = oa_pg_object("orders");
    let index = app.read_with(visual, |this, _| this.navigator.visible_index(&orders)).expect("a visible row");
    hover_row(visual, index);
    assert!(visual.debug_bounds("quick-preview").is_some(), "the card opens after the hover delay");
    assert!(visual.debug_bounds("quick-preview-columns").is_some(), "with the columns the fixture describes");
    assert!(ns_has(visual, "sidebar-tooltip-name public.orders".into()), "the schema-qualified name leads the card");

    // The pointer leaves: the card goes.
    visual.simulate_mouse_move(gpui::point(gpui::px(2.0), gpui::px(2.0)), None, Default::default());
    visual.executor().advance_clock(Duration::from_millis(700));
    settle(visual);
    assert!(visual.debug_bounds("quick-preview").is_none());

    // A row that is not a table, view or materialized view has no card.
    let group = app.read_with(visual, |this, _| this.navigator.visible_rows().iter().position(|row| row.label == "Tables")).expect("the Tables folder");
    hover_row(visual, group);
    assert!(visual.debug_bounds("quick-preview").is_none());
}

#[gpui::test]
fn space_shows_the_card_beside_the_tree_follows_the_arrows_and_escape_or_space_closes_it(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    let orders = oa_pg_object("orders");
    qp_click(&app, visual, &orders);
    assert!(qp_card(&app, visual).is_none());

    visual.simulate_keystrokes("space");
    settle(visual);
    let columns = qp_columns(&app, visual).expect("the fixture describes the table at once");
    assert!(!columns.is_empty(), "{columns:?}");
    let (row, card) = (qp_row_bounds(&app, visual, &orders), visual.debug_bounds("quick-preview").expect("the card is drawn"));
    assert!(card.left() >= row.right() - gpui::px(1.0), "the card is beside the tree, not over the row: {card:?} against {row:?}");
    assert!(card.top() >= row.top() - gpui::px(2.0) && card.top() < row.top() + gpui::px(60.0), "at the height of its row: {card:?} against {row:?}");

    // Space again hides it; Space shows it; Esc closes it (and is not the tree's own Esc).
    visual.simulate_keystrokes("space");
    assert!(qp_card(&app, visual).is_none() && visual.debug_bounds("quick-preview").is_none());
    visual.simulate_keystrokes("space");
    assert!(qp_card(&app, visual).is_some());
    visual.simulate_keystrokes("escape");
    settle(visual);
    assert!(qp_card(&app, visual).is_none() && visual.debug_bounds("quick-preview").is_none());

    // An arrow key moves the selection and the card follows it to the next table, or goes when the row is not one.
    visual.simulate_keystrokes("space");
    visual.simulate_keystrokes("down");
    settle(visual);
    let (selected, shown) = app.read_with(visual, |this, _| (this.navigator.selected().cloned(), this.quick_preview_pinned_row()));
    assert_eq!(shown, selected.filter(|id| matches!(id, NavigatorNodeId::Object { .. })).filter(|id| app.read_with(visual, |this, _| this.quick_preview_supported(id))));

    // Clicking a row that has none closes it.
    visual.simulate_keystrokes("space");
    let group = app.read_with(visual, |this, _| this.navigator.visible_rows().iter().find(|row| row.label == "Tables").map(|row| row.id.clone())).expect("the Tables folder");
    qp_click(&app, visual, &group);
    assert!(qp_card(&app, visual).is_none() && visual.debug_bounds("quick-preview").is_none());
    // Space on a row that has none does nothing, and is not typed into the tree.
    visual.simulate_keystrokes("space");
    assert!(qp_card(&app, visual).is_none());
}

#[gpui::test]
fn on_a_real_driver_the_card_reads_the_columns_once_caches_them_and_a_refresh_drops_the_cache(cx: &mut TestAppContext) {
    let db = SqliteDb::new(ACTIONS_SEED);
    let mut rig = oa_rig(cx, &db);
    let (items, view) = (oa_table(&rig, "items"), oa_table(&rig, "item_names"));
    let (app, key) = (rig.app.clone(), rig.key.clone());
    rig.click_node(&items, "sidebar-row");
    rig.visual.simulate_keystrokes("space");
    wait_until(rig.visual, "the columns", |visual| qp_columns(&app, visual).is_some());
    settle(rig.visual);
    assert_eq!(qp_columns(&app, rig.visual), Some(vec!["id".to_owned(), "name".to_owned()]));
    assert_eq!(qp_reads(&app, rig.visual), 1);
    assert!(rig.visual.debug_bounds("quick-preview-columns").is_some());

    // Closed and shown again: from the cache, no second read.
    rig.visual.simulate_keystrokes("escape");
    rig.visual.simulate_keystrokes("space");
    settle(rig.visual);
    assert_eq!(qp_columns(&app, rig.visual), Some(vec!["id".to_owned(), "name".to_owned()]));
    assert_eq!(qp_reads(&app, rig.visual), 1, "the description was kept");

    // A refresh of the table drops it: the next card reads again.
    rig.visual.simulate_keystrokes("escape");
    app.update(rig.visual, |this, _| this.invalidate_table_properties(&object_node(&key, "main", "main", "items")));
    rig.visual.simulate_keystrokes("space");
    wait_until(rig.visual, "the columns again", |visual| qp_reads(&app, visual) == 2 && qp_columns(&app, visual).is_some());

    // A view has a card too, and hovering a row of a driver with no estimates shows the card as well.
    rig.visual.simulate_keystrokes("escape");
    hover_row(rig.visual, rig.node_index(&view).expect("the view row"));
    wait_until(rig.visual, "the hover card", |visual| visual.debug_bounds("quick-preview-columns").is_some());
}

#[gpui::test]
fn closing_the_card_before_its_read_ends_drops_the_card_and_what_it_was_reading(cx: &mut TestAppContext) {
    let db = SqliteDb::new(ACTIONS_SEED);
    let mut rig = oa_rig(cx, &db);
    let items = oa_table(&rig, "items");
    let app = rig.app.clone();
    rig.click_node(&items, "sidebar-row");
    rig.visual.simulate_keystrokes("space");
    let weak = qp_card(&app, rig.visual).expect("the card is open").downgrade();
    rig.visual.simulate_keystrokes("escape");
    settle(rig.visual);
    assert!(weak.upgrade().is_none(), "nothing keeps the card, so nothing applies its read");
    // What the dropped read would have said never reaches the app: it still works.
    assert!(qp_card(&app, rig.visual).is_none());
    rig.visual.simulate_keystrokes("space");
    wait_until(rig.visual, "the columns", |visual| qp_columns(&app, visual).is_some());
}

#[gpui::test]
fn a_connection_that_cannot_describe_tables_gets_no_card(cx: &mut TestAppContext) {
    let (app, visual, ..) = oa_pg(cx);
    app.read_with(visual, |this, _| {
        assert!(this.quick_preview_supported(&oa_pg_object("orders")));
        // Not an object row, and not a SQL connection.
        assert!(!this.quick_preview_supported(&NavigatorNodeId::Schema { connection: OA_PG.into(), database: "warehouse".into(), schema: "public".into() }));
        assert!(!this.quick_preview_supported(&NavigatorNodeId::Object { connection: crate::ui_fixture::MONGO_ID.into(), database: "sample".into(), schema: String::new(), object: "users".into() }));
    });
}
