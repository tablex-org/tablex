//! Named diagrams: the stored form (kind, key, listing order, what a view's save may not touch, what
//! an older build never sees), a table that is gone from the server, the DDL order of an export.

use std::sync::Arc;

use super::d1::fixture;
use super::*;
use crate::app::results::diagram::export::{ddl_order, ddl_script};
use crate::app::results::diagram::store::{unique_name, DiagramKey, Home, LayoutStore, Member, NamedDiagram, SavedDiagram};

fn store() -> (LayoutStore, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("tablex-named-diagram-{}", uuid::Uuid::new_v4()));
    (LayoutStore::new(dir.clone()), dir)
}

fn member(schema: &str, table: &str) -> Member {
    Member { database: "db".into(), schema: Some(schema.into()), table: table.into() }
}

fn made(store: &LayoutStore, connection: &str, name: &str) -> NamedDiagram {
    let diagram = NamedDiagram::new(connection, name, None);
    store.insert_named(&diagram).unwrap();
    diagram
}

#[test]
fn a_key_without_a_named_id_keeps_the_hash_every_older_build_gave_it() {
    let (store, _dir) = store();
    let key = DiagramKey { connection: "c1".into(), database: "db".into(), schema: Some("public".into()), table: Some("orders".into()), named: None };
    // The field is left out of the stored key, so the name of a layout document is what it was.
    assert_eq!(serde_json::to_string(&key).unwrap(), r#"{"connection":"c1","database":"db","schema":"public","table":"orders"}"#);
    assert_eq!(store.name(&key).len(), 24);
    let named = DiagramKey { named: Some("abc".into()), ..key };
    assert!(serde_json::to_string(&named).unwrap().contains(r#""named":"abc""#));
}

#[test]
fn named_diagrams_list_by_name_whatever_the_order_they_were_made_in() {
    let (store, dir) = store();
    for name in ["zeta", "Alpha", "beta"] {
        made(&store, "c1", name);
    }
    made(&store, "c2", "other connection");
    let names: Vec<String> = store.list_named().unwrap().into_iter().map(|d| d.name).collect();
    assert_eq!(names, ["Alpha", "beta", "other connection", "zeta"]);
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn a_named_diagram_is_stored_apart_from_the_layouts_so_an_older_build_never_sees_it() {
    let (store, dir) = store();
    let diagram = made(&store, "c1", "Sales");
    assert_eq!(super::super::store::stored_diagrams(&dir), 0, "the layout documents are untouched");
    assert!(store.raw(&diagram.key()).is_some());
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn edits_to_the_name_and_tables_apply_one_at_a_time_and_a_view_save_never_undoes_them() {
    let (store, dir) = store();
    let diagram = made(&store, "c1", "Sales");
    let key = diagram.key();
    let updated = store
        .update_named(&diagram.id, |saved| {
            saved.add_members(&[member("public", "orders"), member("crm", "customers")]);
            saved.name = "Sales 2".into();
        })
        .unwrap()
        .unwrap();
    assert_eq!((updated.name.as_str(), updated.members.len()), ("Sales 2", 2));
    assert_eq!(updated.home, Some(Home { database: "db".into(), schema: Some("public".into()) }), "the first table gives the home");

    // A view that loaded the diagram before the edit saves its own copy (positions, notes): the name and
    // the tables stay what the app wrote.
    let stale = SavedDiagram { key: key.clone(), name: "Sales".into(), members: Vec::new(), ..SavedDiagram::default() };
    store.save(&key, &stale).unwrap();
    let loaded = store.load(&key).unwrap().unwrap();
    assert_eq!((loaded.name.as_str(), loaded.members.len()), ("Sales 2", 2));
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn a_view_save_does_not_bring_a_deleted_diagram_back_and_forget_does_not_delete_one() {
    let (store, dir) = store();
    let diagram = made(&store, "c1", "Sales");
    let key = diagram.key();
    store.forget(&key).unwrap();
    assert!(store.load(&key).unwrap().is_some(), "a view forgets positions, never the diagram");
    assert!(store.delete_named(&diagram.id).unwrap());
    store.save(&key, &SavedDiagram { key: key.clone(), ..SavedDiagram::default() }).unwrap();
    assert_eq!(store.load(&key).unwrap(), None);
    assert!(!store.delete_named(&diagram.id).unwrap(), "nothing left to delete");
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn a_duplicate_keeps_the_tables_and_the_layout_but_not_the_pending_changes() {
    let (store, dir) = store();
    let diagram = made(&store, "c1", "Sales");
    store
        .update_named(&diagram.id, |saved| {
            saved.add_members(&[member("public", "orders")]);
            saved.entities.push(super::super::store::SavedEntity { schema: Some("public".into()), table: "orders".into(), x: 10.0, y: 20.0, extra: Default::default() });
            saved.draft = vec![crate::sql_ddl::Change::DropTable { table: crate::sql_ddl::TableId::new(Some("public"), "orders"), cascade: false }];
        })
        .unwrap();
    let copy = store.duplicate_named(&diagram.id, "copyid", "Sales copy").unwrap().unwrap();
    assert_eq!((copy.id.as_str(), copy.name.as_str(), copy.members.len()), ("copyid", "Sales copy", 1));
    let saved = store.load(&copy.key()).unwrap().unwrap();
    assert_eq!(saved.entities.len(), 1);
    assert!(saved.draft.is_empty() && saved.applying.is_empty());
    assert_eq!(store.load(&diagram.key()).unwrap().unwrap().draft.len(), 1, "the original keeps its changes");
    assert_eq!(store.duplicate_named("missing", "x", "x").unwrap(), None);
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn a_named_diagram_of_a_newer_build_is_listed_by_nobody_and_left_as_it_is() {
    let (store, dir) = store();
    let diagram = made(&store, "c1", "Sales");
    let key = diagram.key();
    let newer = format!(r#"{{"version":99,"key":{{"connection":"c1","named":"{}"}},"name":"Future","shiny":true}}"#, diagram.id);
    store.put_raw(&key, &newer);
    assert!(store.list_named().unwrap().is_empty());
    assert!(matches!(store.load(&key), Err(super::super::store::StoreError::Newer(99))));
    assert!(store.update_named(&diagram.id, |saved| saved.name = "x".into()).is_err());
    assert_eq!(store.raw(&key).as_deref(), Some(newer.as_str()));
    // A damaged document is skipped by the list too.
    store.put_raw(&key, "{ not json");
    assert!(store.list_named().unwrap().is_empty());
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn an_older_document_without_the_new_fields_reads_with_the_defaults() {
    let (store, dir) = store();
    let key = DiagramKey { connection: "c1".into(), database: "db".into(), schema: Some("public".into()), ..DiagramKey::default() };
    store.put_raw(&key, r#"{"version":1,"key":{"connection":"c1","database":"db","schema":"public"},"entities":[]}"#);
    let saved = store.load(&key).unwrap().unwrap();
    assert!(saved.name.is_empty() && saved.members.is_empty() && saved.home.is_none());
    assert!(saved.is_blank());
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn a_diagram_name_that_is_taken_gets_a_number() {
    assert_eq!(unique_name("Diagram", ["Other"].into_iter()), "Diagram");
    assert_eq!(unique_name("Diagram", ["diagram"].into_iter()), "Diagram 2");
    assert_eq!(unique_name("Diagram", ["Diagram", "DIAGRAM 2"].into_iter()), "Diagram 3");
}

// ---- tables the server no longer has ----------------------------------------------------------

#[test]
fn a_table_the_server_no_longer_has_is_a_missing_entity_not_an_error() {
    let entries = vec![
        (table("orders"), RelatedProperties::Ready(Arc::new(simple(&["name"])))),
        (table("gone"), RelatedProperties::Missing),
        (table("slow"), RelatedProperties::Failed("boom".into())),
    ];
    let graph = DiagramGraph::build_schema(&entries);
    let state = |name: &str| graph.entities.iter().find(|e| e.table.table == name).unwrap().state.clone();
    assert_eq!(state("gone"), EntityState::Missing);
    assert_eq!(state("slow"), EntityState::Failed("boom".into()));
    assert_eq!(state("orders"), EntityState::Ready);
}

// ---- DDL export ---------------------------------------------------------------------------

#[test]
fn the_ddl_of_a_diagram_lists_parents_before_the_tables_that_reference_them() {
    // The fixture graph: orders -> customers, order_items -> orders (see `d1::fixture`).
    let graph = fixture();
    let order = ddl_order(&graph);
    assert_eq!(order.len(), graph.entities.len());
    let position = |name: &str| order.iter().position(|&i| graph.entities[i].table.table == name).unwrap();
    for relation in graph.relations.iter().filter(|r| r.child != r.parent) {
        let (child, parent) = (&graph.entities[relation.child.0], &graph.entities[relation.parent.0]);
        assert!(position(&parent.table.table) < position(&child.table.table), "{} before {}", parent.table.table, child.table.table);
    }
}

#[test]
fn the_ddl_order_breaks_a_cycle_by_name_and_leaves_out_what_is_not_on_the_server() {
    let mut a = simple(&[]);
    a.foreign_keys = Some(vec![fk("a_b", "a", &["id"], "b", &["id"])]);
    let mut b = simple(&[]);
    b.foreign_keys = Some(vec![fk("b_a", "b", &["id"], "a", &["id"])]);
    let entries = vec![
        (table("b"), RelatedProperties::Ready(Arc::new(b))),
        (table("a"), RelatedProperties::Ready(Arc::new(a))),
        (table("gone"), RelatedProperties::Missing),
        (table("loading"), RelatedProperties::Loading),
    ];
    let graph = DiagramGraph::build_schema(&entries);
    let names: Vec<&str> = ddl_order(&graph).into_iter().map(|i| graph.entities[i].table.table.as_str()).collect();
    assert_eq!(names, ["a", "b"], "a cycle goes in name order; the missing and the loading tables have no DDL");
}

#[test]
fn the_ddl_script_ends_each_statement_names_the_tables_without_one_and_is_none_when_no_table_has_any() {
    let tables = vec![
        ("customers".to_owned(), Some("CREATE TABLE customers (id int)".to_owned())),
        ("legacy".to_owned(), None),
        ("orders".to_owned(), Some("CREATE TABLE orders (id int);\n".to_owned())),
    ];
    let script = ddl_script(&tables).unwrap();
    assert_eq!(script, "CREATE TABLE customers (id int);\n\n-- legacy: no DDL from this connection\n\nCREATE TABLE orders (id int);\n\n");
    assert_eq!(ddl_script(&[("a".into(), None), ("b".into(), Some("  ".into()))]), None);
}

#[test]
fn every_export_format_works_for_a_diagram_with_tables_of_two_schemas() {
    use crate::app::results::diagram::export::ExportFormat;
    // The same table name in two schemas, a missing table, and a key across the schemas.
    let at = |schema: &str, name: &str| TableRef { database: "db".into(), schema: Some(schema.into()), table: name.into() };
    let mut orders = simple(&["customer_id"]);
    orders.foreign_keys = Some(vec![fk("orders_customer", "orders", &["customer_id"], "crm.customers", &["id"])]);
    let entries = vec![
        (at("sales", "orders"), RelatedProperties::Ready(Arc::new(orders))),
        (at("crm", "customers"), RelatedProperties::Ready(Arc::new(simple(&["name"])))),
        (at("crm", "orders"), RelatedProperties::Ready(Arc::new(simple(&[])))),
        (at("crm", "gone"), RelatedProperties::Missing),
    ];
    let request = super::d1::request(DiagramGraph::build_schema(&entries));
    assert_eq!(request.graph.relations.len(), 1);
    let mermaid = String::from_utf8(request.render(ExportFormat::Mermaid).unwrap()).unwrap();
    assert!(mermaid.contains("sales_orders") && mermaid.contains("crm_orders"), "the two `orders` stay two entities: {mermaid}");
    let svg = String::from_utf8(request.render(ExportFormat::Svg).unwrap()).unwrap();
    assert!(svg.contains("missing"), "the missing table is marked");
    for format in [ExportFormat::Png, ExportFormat::Dbml, ExportFormat::Json] {
        assert!(!request.render(format).unwrap().is_empty(), "{format:?}");
    }
    let json: serde_json::Value = serde_json::from_slice(&request.render(ExportFormat::Json).unwrap()).unwrap();
    assert_eq!(json["kind"], "schema");
    assert_eq!(json["tables"].as_array().unwrap().len(), 4);
}

#[test]
fn a_key_to_a_table_of_another_database_links_the_two_tables_of_a_named_diagram() {
    // MySQL names the database as the schema: `orders` of database `a` references `b.customers`.
    let at = |database: &str, name: &str| TableRef { database: database.into(), schema: Some(database.into()), table: name.into() };
    let mut orders = simple(&["customer_id"]);
    orders.foreign_keys = Some(vec![fk("orders_customer", "orders", &["customer_id"], "b.customers", &["id"])]);
    let entries = vec![
        (at("a", "orders"), RelatedProperties::Ready(Arc::new(orders))),
        (at("b", "customers"), RelatedProperties::Ready(Arc::new(simple(&["name"])))),
    ];
    let graph = DiagramGraph::build_schema(&entries);
    assert_eq!(graph.relations.len(), 1, "the key is drawn");
    assert_eq!(graph.external_relations, 0);
    let relation = &graph.relations[0];
    assert_eq!((graph.entities[relation.child.0].table.table.as_str(), graph.entities[relation.parent.0].table.database.as_str()), ("orders", "b"));
}
