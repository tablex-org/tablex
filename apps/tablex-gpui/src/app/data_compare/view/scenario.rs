//! The Data Compare scenarios of the offscreen sweep (`tests/ui_sweep_capture.rs`): a tab over two tables held in memory (no server),
//! so the layout of a finished compare, and of the options before one, can be captured.

use std::sync::Arc;

use arrow_array::{ArrayRef, Int64Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema};
use engine_driver_api::sql::TableColumn;
use engine_driver_api::PageColumn;
use gpui::{Context, Window};

use super::super::super::data_transfer::reader::{Page, PageFeed, Query, ReadError, SnapshotState};
use super::super::super::data_transfer::Namespace;
use super::super::super::*;
use super::super::{Catalog, InjectedFeeds, TableInfo};
use super::DataCompareView;

const COLUMNS: [&str; 4] = ["id", "name", "email", "tier"];

type Row = (i64, [Option<&'static str>; 3]);

const LONG_NAME: &str = "Globex International Trading Company, Northern Europe regional office and distribution centre";

/// Rows 2 and 3 differ (a NULL and a long text on one side), 4 and 5 are only here, the rest are the same.
fn source() -> Vec<Row> {
    vec![
        (1, [Some("Acme Corporation"), Some("billing@acme.example"), Some("gold")]),
        (2, [Some(LONG_NAME), Some("accounts@globex.example"), Some("silver")]),
        (3, [Some("Initech"), Some("ap@initech.example"), Some("bronze")]),
        (4, [Some("Umbrella Holdings"), Some("finance@umbrella.example"), None]),
        (5, [Some("Hooli"), Some("pay@hooli.example"), Some("gold")]),
        (7, [Some("Wayne Enterprises"), Some("ap@wayne.example"), Some("silver")]),
    ]
}

/// Rows 6 and 8 are only here.
fn target() -> Vec<Row> {
    vec![
        (1, [Some("Acme Corporation"), Some("billing@acme.example"), Some("gold")]),
        (2, [None, Some("accounts@globex.example"), Some("bronze")]),
        (3, [Some("Initech Ltd."), Some("ap@initech.example"), Some("bronze")]),
        (6, [Some("Pied Piper"), Some("ops@piedpiper.example"), Some("bronze")]),
        (7, [Some("Wayne Enterprises"), Some("ap@wayne.example"), Some("silver")]),
        (8, [Some("Stark Industries"), Some("ap@stark.example"), Some("gold")]),
    ]
}

struct Table(Vec<Row>);

impl PageFeed for Table {
    fn begin_table(&mut self) -> SnapshotState {
        SnapshotState::Held
    }

    /// The whole table in one page.
    fn fetch(&mut self, _: &Query, _: u64, _: u64) -> Result<Page, ReadError> {
        let text = |at: usize| -> ArrayRef { Arc::new(StringArray::from(self.0.iter().map(|(_, cells)| cells[at]).collect::<Vec<_>>())) };
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("name", DataType::Utf8, true),
            Field::new("email", DataType::Utf8, true),
            Field::new("tier", DataType::Utf8, true),
        ]));
        let ids: ArrayRef = Arc::new(Int64Array::from(self.0.iter().map(|(id, _)| *id).collect::<Vec<_>>()));
        let batch = RecordBatch::try_new(schema, vec![ids, text(0), text(1), text(2)]).expect("a batch");
        let columns = COLUMNS
            .iter()
            .map(|name| PageColumn { id: (*name).into(), name: (*name).into(), data_type: if *name == "id" { "int8" } else { "text" }.into(), nullable: *name != "id" })
            .collect();
        Ok(Page::new(batch, columns, false))
    }
}

/// `public` has `payments` (and no `invoices`), `analytics` has `invoices` (and no `payments`): the unmatched of a list of pairs.
struct Tables {
    schema: String,
}

impl Catalog for Tables {
    fn tables(&mut self) -> Result<Vec<String>, String> {
        let names: &[&str] = if self.schema == "public" { &["customers", "customers_archive", "orders", "payments"] } else { &["customers", "customers_archive", "invoices", "orders"] };
        Ok(names.iter().map(|name| (*name).to_owned()).collect())
    }

    fn describe(&mut self, _: &str) -> Result<Option<TableInfo>, String> {
        let column = |name: &str, data_type: &str, primary_key: bool| TableColumn { name: name.into(), data_type: data_type.into(), nullable: !primary_key, primary_key, ..TableColumn::default() };
        Ok(Some(TableInfo { columns: vec![column("id", "bigint", true), column("name", "text", false), column("email", "text", false), column("tier", "text", false)], key: vec!["id".into()], unique: vec![], no_rollback: None, parents: vec![] }))
    }
}

impl AppRoot {
    /// Opens the tab on `warehouse.public.customers` over the in-memory tables (`warehouse.analytics.customers` is the target's).
    pub(in crate::app) fn open_scenario_data_compare(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.data_compare_injected = Some(Arc::new(InjectedFeeds {
            catalog: Box::new(|namespace| Box::new(Tables { schema: namespace.schema.clone() })),
            feed: Box::new(|namespace, table| {
                let public = namespace.schema == "public";
                Box::new(Table(match table {
                    // The same rows on both sides.
                    "customers_archive" => source(),
                    // The target lacks the last two rows.
                    "orders" if !public => source()[..4].to_vec(),
                    "orders" => source(),
                    // `customers`, and what a query reads.
                    _ if public => source(),
                    _ => target(),
                }))
            }),
        }));
        let namespace = Namespace { connection: crate::ui_fixture::POSTGRES_ID.to_owned(), database: "warehouse".into(), schema: "public".into() };
        self.open_data_compare(namespace, "customers".into(), window, cx);
    }
}

impl DataCompareView {
    /// Picks `warehouse.analytics` as the target schema: its tables are listed and the one named like the source is chosen.
    pub(in crate::app) fn scenario_pick_target(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let target = Namespace { schema: "analytics".into(), ..self.source.clone() };
        self.apply_namespaces(vec![self.source.clone(), target.clone()], Some(target.clone()), window, cx);
        let access = self.access(&target.connection, cx);
        self.load_tables(access, window, cx);
        cx.notify();
    }

    /// Options typed in before a run.
    pub(in crate::app) fn scenario_options(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ignore_input.update(cx, |input, cx| input.set_value("updated_at, notes", window, cx));
        self.tolerance_input.update(cx, |input, cx| input.set_value("0.01", window, cx));
        cx.notify();
    }

    pub(in crate::app) fn scenario_compare(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.compare(window, cx);
    }

    /// One delete checked (the other stays out of the script) and the script shown.
    pub(in crate::app) fn scenario_script(&mut self, cx: &mut Context<Self>) {
        self.set_included(&[4], true, cx);
        self.preview_script(cx);
    }

    /// The scope of many tables: every pair that has both sides ticked, compared, the pair `at` shown and the script of the ticked pairs.
    pub(in crate::app) fn scenario_tables(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_scope(super::Scope::Tables, window, cx);
    }

    pub(in crate::app) fn scenario_tick_all(&mut self, cx: &mut Context<Self>) {
        self.tick_all(true, cx);
    }

    pub(in crate::app) fn scenario_show_pair(&mut self, at: usize, cx: &mut Context<Self>) {
        self.show_pair(at, cx);
    }

    pub(in crate::app) fn scenario_many_script(&mut self, cx: &mut Context<Self>) {
        self.many.delete_extra = true;
        self.preview_many(cx);
    }

    /// The scope of two queries, typed in.
    pub(in crate::app) fn scenario_queries(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_scope(super::Scope::Queries, window, cx);
        self.many.source_query.update(cx, |input, cx| input.set_value("SELECT id, name, email, tier\nFROM public.customers\nWHERE tier IS NOT NULL OR id < 5", window, cx));
        self.many.target_query.update(cx, |input, cx| input.set_value("SELECT id, name, email, tier\nFROM analytics.customers", window, cx));
        cx.notify();
    }

    pub(in crate::app) fn scenario_read_columns(&mut self, cx: &mut Context<Self>) {
        self.read_query_columns(cx);
    }
}
