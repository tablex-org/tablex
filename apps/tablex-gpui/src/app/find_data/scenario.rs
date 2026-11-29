//! The Find Data scenario (`TABLEX_SEED_FIND_DATA=1` with the connection tree): a tab over the PostgreSQL fixture's `public` schema
//! with a finished search in it, so the layout can be captured without a server.

use gpui::{Context, Window};

use super::super::data_transfer::Namespace;
use super::super::*;
use super::run::TableDone;
use super::sql::{Cell, ColKind, Hit};

fn cell(column: &str, text: &str, needle: &str) -> Cell {
    let start = text.to_lowercase().find(needle).unwrap_or(0);
    Cell { column: column.into(), kind: ColKind::Text, text: text.into(), range: start..start + needle.len(), value: Some(text.into()) }
}

fn hit(id: &str, cells: Vec<Cell>) -> Hit {
    Hit { key: vec![Some(id.into())], cells }
}

fn table(name: &str, hits: Vec<Hit>, error: Option<&str>) -> TableDone {
    TableDone {
        table: name.into(),
        sql: Some(format!("SELECT \"id\", \"name\", \"email\"\nFROM \"public\".\"{name}\"\nWHERE \"name\" ILIKE '%acme%' ESCAPE '!'\n   OR \"email\" ILIKE '%acme%' ESCAPE '!'\nLIMIT 50")),
        key: vec![("id".into(), "integer".into())],
        hits,
        error: error.map(str::to_owned),
        limited: false,
    }
}

impl AppRoot {
    /// Opens the tab on `warehouse.public` with a search for `acme` already done.
    pub(in crate::app) fn open_scenario_find_data(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let namespace = Namespace { connection: crate::ui_fixture::POSTGRES_ID.to_owned(), database: "warehouse".into(), schema: "public".into() };
        self.open_find_data(namespace, window, cx);
        let Some(view) = self.find_datas.values().next().cloned() else { return };
        let done = vec![
            table(
                "customers",
                vec![
                    hit("12", vec![cell("name", "Acme Corporation", "acme")]),
                    hit("48", vec![cell("email", "billing@acme-supplies.example", "acme")]),
                    hit("97", vec![cell("name", "Pacific Acme Ltd", "acme"), cell("email", "office@pacific-acme.example", "acme")]),
                ],
                None,
            ),
            table("orders", vec![hit("3021", vec![cell("note", "Deliver to the Acme warehouse, dock 4", "acme")]), hit("3188", vec![cell("note", "acme rush order", "acme")])], None),
            table("invoices", Vec::new(), Some("permission denied for table invoices")),
            table("shipments", vec![hit("77", vec![cell("carrier", "ACME Freight", "acme")])], None),
        ];
        view.update(cx, |view, cx| {
            view.show_tables(vec!["customers", "invoices", "orders", "products", "shipments", "suppliers"], cx);
            view.show_results("acme", 6, done, window, cx);
        });
    }
}
