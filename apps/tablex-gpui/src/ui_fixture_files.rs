//! The `data-files` scenario: what the UI fixture engine answers for the "Files" connection that
//! File > Open Data File creates (`app::data_files`): an in-memory DuckDB (`memory` database,
//! `main` schema) with one view per file opened. The scenario harness has no DuckDB driver, so the
//! views and their rows are made up here, the way the driver would list them (alphabetically, as
//! views, with DuckDB's type names). Everything is generated on request.

use crate::catalog::CatalogColumn;
use crate::navigator::{self, KindOfObject, LoadRequest, LoadedChild, ObjectGroup};
use crate::ui_fixture_showcase::{
    batch, text, Cell, Kind, Lcg, COUNTRIES, DAY_2026, FIRST_NAMES, LAST_NAMES, SECONDS_PER_DAY,
};
use arrow_array::RecordBatch;

/// The Files connection: the id `app::data_files` gives it.
pub const ID: &str = "7461626c-6578-4669-6c65-730000000001";
pub const DATABASE: &str = "memory";
pub const SCHEMA: &str = "main";

/// `(view, columns as `(name, DuckDB type)`, rows)`: the files opened, named after their files
/// (`customers.json`, `events.parquet`, `orders.csv`, `products.tsv`).
type FixtureView<'a> = (&'a str, &'a [(&'a str, &'a str)], usize);

const VIEWS: [FixtureView<'static>; 4] = [
    (
        "customers",
        &[
            ("id", "BIGINT"),
            ("name", "VARCHAR"),
            ("email", "VARCHAR"),
            ("country", "VARCHAR"),
            ("plan", "VARCHAR"),
            ("signed_up", "DATE"),
        ],
        120,
    ),
    (
        "events",
        &[
            ("event_id", "BIGINT"),
            ("user_id", "BIGINT"),
            ("event", "VARCHAR"),
            ("page", "VARCHAR"),
            ("ts", "TIMESTAMP"),
            ("duration_ms", "BIGINT"),
        ],
        500,
    ),
    (
        "orders",
        &[
            ("order_id", "BIGINT"),
            ("customer_id", "BIGINT"),
            ("order_date", "DATE"),
            ("status", "VARCHAR"),
            ("items", "BIGINT"),
            ("total", "DOUBLE"),
            ("country", "VARCHAR"),
        ],
        240,
    ),
    (
        "products",
        &[
            ("sku", "VARCHAR"),
            ("name", "VARCHAR"),
            ("category", "VARCHAR"),
            ("price", "DOUBLE"),
            ("in_stock", "BOOLEAN"),
        ],
        48,
    ),
];

fn view(object: &str) -> Option<&'static FixtureView<'static>> {
    VIEWS.iter().find(|view| view.0 == object)
}

/// Whether `object` of `schema` is one of the views (the fixture's other tables are not).
pub fn has_view(schema: &str, object: &str) -> bool {
    schema == SCHEMA && view(object).is_some()
}

/// The tree nodes the Files connection answers (`None`: another connection's request).
pub fn load(request: &LoadRequest) -> Option<Result<Vec<LoadedChild>, String>> {
    Some(Ok(match request {
        LoadRequest::Databases { connection } if connection == ID => vec![navigator::database_child(connection, DATABASE)],
        LoadRequest::Schemas { connection, database } if connection == ID => {
            vec![navigator::schema_child(connection, database, SCHEMA)]
        }
        LoadRequest::Objects { connection, database, schema, group } if connection == ID => match group {
            ObjectGroup::Views => VIEWS
                .iter()
                .map(|view| navigator::object_child(connection, database, schema, view.0, KindOfObject::View))
                .collect(),
            _ => Vec::new(),
        },
        LoadRequest::Columns { connection, database, schema, object } if connection == ID => view(object)
            .map(|view| view.1)
            .unwrap_or_default()
            .iter()
            .map(|column| navigator::column_child(connection, database, schema, object, column.0))
            .collect(),
        _ => return None,
    }))
}

/// The columns a view's data tab shows.
pub fn catalog_columns(object: &str) -> Vec<CatalogColumn> {
    view(object)
        .map(|view| view.1)
        .unwrap_or_default()
        .iter()
        .map(|(name, data_type)| CatalogColumn {
            name: (*name).into(),
            data_type: (*data_type).into(),
            nullable: true,
            is_generated: Some(false),
            auto_increment: Some(false),
            ..CatalogColumn::default()
        })
        .collect()
}

const EVENTS: [&str; 5] = ["page_view", "click", "add_to_cart", "checkout", "search"];
const PAGES: [&str; 6] = ["/", "/products", "/cart", "/checkout", "/search", "/account"];
const STATUSES: [&str; 4] = ["shipped", "delivered", "pending", "refunded"];
const PLANS: [&str; 3] = ["free", "pro", "team"];
const CATEGORIES: [&str; 5] = ["Audio", "Office", "Kitchen", "Outdoor", "Toys"];
const PRODUCT_NAMES: [&str; 12] = [
    "Desk lamp", "Notebook", "Water bottle", "Headphones", "Backpack", "Keyboard", "Mug", "Tent", "Puzzle", "Speaker", "Stapler",
    "Blender",
];

fn row(object: &str, index: usize) -> Vec<Cell> {
    let mut random = Lcg(index as u64 * 7919 + object.len() as u64 * 31 + 5);
    let at = index as i64;
    match object {
        "customers" => {
            let (first, last) = (FIRST_NAMES[index % 20], LAST_NAMES[(index * 7 + index / 20) % 20]);
            vec![
                Cell::Int(at + 1),
                Cell::Text(format!("{first} {last}")),
                Cell::Text(format!("{}.{}@example.com", first.to_lowercase(), last.to_lowercase())),
                text(COUNTRIES[random.below(10) as usize]),
                text(PLANS[random.below(3) as usize]),
                Cell::Date(DAY_2026 - 600 + random.below(590) as i32),
            ]
        }
        "events" => vec![
            Cell::Int(100_000 + at),
            Cell::Int(1 + random.below(120) as i64),
            text(EVENTS[random.below(5) as usize]),
            text(PAGES[random.below(6) as usize]),
            Cell::Timestamp((i64::from(DAY_2026) + 330) * SECONDS_PER_DAY + at * 37 + random.below(30) as i64),
            Cell::Int(20 + random.below(2400) as i64),
        ],
        "orders" => {
            let items = 1 + random.below(5) as i64;
            vec![
                Cell::Int(10_001 + at),
                Cell::Int(1 + random.below(120) as i64),
                Cell::Date(DAY_2026 + (index as i32 * 4) / 3 + random.below(2) as i32),
                text(STATUSES[random.below(4) as usize]),
                Cell::Int(items),
                Cell::Float((items as f64 * (9.0 + random.below(9000) as f64 / 100.0) * 100.0).round() / 100.0),
                text(COUNTRIES[random.below(10) as usize]),
            ]
        }
        _ => vec![
            Cell::Text(format!("SKU-{:04}", 1000 + index * 7)),
            text(PRODUCT_NAMES[index % 12]),
            text(CATEGORIES[random.below(5) as usize]),
            Cell::Float(5.0 + random.below(19500) as f64 / 100.0),
            Cell::Bool(random.below(6) != 0),
        ],
    }
}

fn kind(data_type: &str) -> Kind {
    match data_type {
        "BIGINT" => Kind::Int,
        "DOUBLE" => Kind::Float,
        "DATE" => Kind::Date,
        "TIMESTAMP" => Kind::Timestamp,
        "BOOLEAN" => Kind::Bool,
        _ => Kind::Text,
    }
}

/// One page of a view's rows: `(batches, total)`.
pub fn table_page(object: &str, offset: u64, limit: i64) -> Result<(Vec<RecordBatch>, i64), String> {
    let Some(&(_, columns, total)) = view(object) else {
        return Ok((Vec::new(), 0));
    };
    let start = usize::try_from(offset).unwrap_or(usize::MAX).min(total);
    let end = start.saturating_add(limit.max(1) as usize).min(total);
    if start == end {
        return Ok((Vec::new(), total as i64));
    }
    let columns: Vec<(&str, Kind)> = columns.iter().map(|(name, data_type)| (*name, kind(data_type))).collect();
    let rows: Vec<Vec<Cell>> = (start..end).map(|index| row(object, index)).collect();
    Ok((vec![batch(&columns, &rows)?], total as i64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_view_pages_its_rows_under_its_columns() {
        for (name, columns, total) in VIEWS {
            let (batches, count) = table_page(name, 0, 50).unwrap();
            assert_eq!(count as usize, total, "{name}");
            assert_eq!(batches[0].num_columns(), columns.len(), "{name}");
            assert_eq!(batches[0].num_rows(), total.min(50), "{name}");
            assert_eq!(catalog_columns(name).len(), columns.len(), "{name}");
        }
        assert!(table_page("orders", 10_000, 50).unwrap().0.is_empty());
    }

    #[test]
    fn the_files_connection_lists_its_views_as_views_and_nothing_else() {
        let request = |group| LoadRequest::Objects { connection: ID.into(), database: DATABASE.into(), schema: SCHEMA.into(), group };
        let views = load(&request(ObjectGroup::Views)).unwrap().unwrap();
        assert_eq!(views.len(), VIEWS.len());
        assert!(load(&request(ObjectGroup::Tables)).unwrap().unwrap().is_empty());
        assert!(load(&LoadRequest::Databases { connection: "other".into() }).is_none());
    }
}
