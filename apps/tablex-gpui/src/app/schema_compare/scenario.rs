//! The Schema Compare scenario (`TABLEX_UI_SCENARIO=schema-compare`): a tab over two schemas of the PostgreSQL fixture, already
//! compared, so the layout can be captured without a server. Fixture names only.

use engine_driver_api::sql::{ConstraintKind, TableColumn, TableConstraint, TableForeignKey, TableIndex, TableProperties};
use gpui::{Context, Window};

use super::super::data_transfer::Namespace;
use super::super::*;
use crate::connections::ConnectionKind;
use crate::sql_ddl::compare::{SchemaSnapshot, SnapObject};

fn column(name: &str, data_type: &str, nullable: bool) -> TableColumn {
    TableColumn { name: name.into(), data_type: data_type.into(), nullable, ..TableColumn::default() }
}

fn serial(name: &str, sequence: &str) -> TableColumn {
    let mut column = column(name, "integer", false);
    column.default_expression = Some(format!("nextval('{sequence}'::regclass)"));
    column.auto_increment = Some(true);
    column.primary_key = true;
    column
}

fn table(columns: Vec<TableColumn>, indexes: Vec<(&str, &str)>, foreign_keys: Vec<(&str, &str, &str)>) -> SnapObject {
    let key: Vec<String> = columns.iter().filter(|column| column.primary_key).map(|column| column.name.clone()).collect();
    let keys = (!key.is_empty()).then(|| vec![TableConstraint { name: "pk".into(), kind: ConstraintKind::PrimaryKey, columns: key, definition: None }]);
    let indexes = indexes
        .into_iter()
        .map(|(name, column)| TableIndex { name: name.into(), columns: vec![column.into()], unique: false, primary: false, method: Some("btree".into()), definition: None })
        .collect();
    let foreign_keys = foreign_keys
        .into_iter()
        .map(|(name, column, referenced)| TableForeignKey {
            name: name.into(),
            table: String::new(),
            columns: vec![column.into()],
            referenced_table: referenced.into(),
            referenced_columns: vec!["id".into()],
            on_update: Some("NO ACTION".into()),
            on_delete: Some("CASCADE".into()),
            definition: None,
        })
        .collect();
    SnapObject { view: false, properties: Some(TableProperties { columns, keys, foreign_keys: Some(foreign_keys), indexes: Some(indexes), ..TableProperties::default() }) }
}

fn view(sql: &str) -> SnapObject {
    SnapObject { view: true, properties: Some(TableProperties { ddl: Some(sql.into()), ..TableProperties::default() }) }
}

/// `(source, target)`: orders differs, customers and products are the same, invoices is new, archive_2019 only the target has.
pub(in crate::app) fn snapshots() -> (SchemaSnapshot, SchemaSnapshot) {
    let customers = |seq: &str| table(vec![serial("id", seq), column("name", "text", false), column("email", "varchar(120)", true)], vec![("customers_email", "email")], vec![]);
    let products = |seq: &str| table(vec![serial("id", seq), column("title", "text", false), column("price", "numeric(10,2)", true)], vec![], vec![]);
    let side = |schema: &str, objects: Vec<(&str, SnapObject)>| SchemaSnapshot {
        kind: ConnectionKind::Postgres,
        qualifier: Some(schema.into()),
        objects: objects.into_iter().map(|(name, object)| (name.to_owned(), object)).collect(),
    };
    let source = side(
        "public",
        vec![
            ("customers", customers("customers_id_seq")),
            ("products", products("products_id_seq")),
            (
                "orders",
                table(
                    vec![serial("id", "orders_id_seq"), column("customer_id", "integer", true), column("status", "text", false), column("placed_at", "timestamp without time zone", true), column("note", "text", true)],
                    vec![("orders_status", "status"), ("orders_customer", "customer_id")],
                    vec![("orders_customer_fk", "customer_id", "public.customers")],
                ),
            ),
            ("invoices", table(vec![serial("id", "invoices_id_seq"), column("order_id", "integer", false), column("amount", "numeric(12,2)", false)], vec![], vec![("invoices_order_fk", "order_id", "public.orders")])),
            ("order_totals", view("SELECT o.id, count(*) FROM public.orders o GROUP BY o.id")),
        ],
    );
    let target = side(
        "analytics",
        vec![
            ("customers", customers("other_seq")),
            ("products", products("products_id_seq")),
            (
                "orders",
                table(
                    vec![serial("id", "orders_id_seq"), column("customer_id", "integer", true), column("status", "varchar(20)", false), column("legacy_code", "integer", true)],
                    vec![("orders_legacy", "legacy_code")],
                    vec![],
                ),
            ),
            ("archive_2019", table(vec![serial("id", "archive_2019_id_seq"), column("payload", "text", true)], vec![], vec![])),
            ("order_totals", view("SELECT o.id, count(*) AS n FROM analytics.orders o GROUP BY o.id")),
        ],
    );
    (source, target)
}

impl AppRoot {
    /// Opens the tab on the fixture's `warehouse.public` against `warehouse.analytics`, with the demo result in it.
    pub(in crate::app) fn open_scenario_schema_compare(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let connection = crate::ui_fixture::POSTGRES_ID.to_owned();
        let namespace = |schema: &str| Namespace { connection: connection.clone(), database: "warehouse".into(), schema: schema.into() };
        self.open_schema_compare(namespace("public"), Some(namespace("analytics")), window, cx);
        let Some(view) = self.schema_compares.values().next().cloned() else { return };
        let (source, target) = snapshots();
        view.update(cx, |view, cx| view.show_snapshots(source, target, "orders", window, cx));
    }
}
