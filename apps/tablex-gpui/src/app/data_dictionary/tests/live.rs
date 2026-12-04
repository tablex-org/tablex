//! Live checks of the data dictionary against real servers, through the real driver dylibs. `#[ignore]`d: each needs its own test
//! server and builds the driver in release mode (into `rust-engine/target/release`, delete it afterwards).
//!
//! ```text
//! TABLEX_TEST_PG_URI=postgres://tablex:tablex@127.0.0.1:55432/tablex \
//! TABLEX_TEST_MONGO_URI=mongodb://127.0.0.1:27017 \
//!   cargo test -p tablex-gpui --bin tablex-gpui data_dictionary::live -- --ignored --nocapture --test-threads=1
//! ```

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use engine_driver_api::sql::TableProperties;
use engine_driver_conformance::harness::{Conn, Ctx, Failure};

use super::super::data_transfer::Namespace;
use super::super::schema_compare::read::{describe_one, describe_pages, list_all_objects, list_objects, session_supports_schemas, SchemaReader};
use super::super::table_stats::{parse_stats, stats_sql};
use super::job::{read_objects, MongoSource, SessionMongo};
use crate::connections::ConnectionKind;
use crate::data_dictionary::{Dictionary, Format, Include, ObjectKind};
use crate::sql_ddl::live::dylib;

/// The reader of a tab (`DriverReader`) over the harness' connection, with the schema-wide listing.
struct LiveReader<'a, 'b> {
    conn: &'a mut Conn<'b>,
    namespace: Namespace,
    supports_schemas: bool,
}

impl SchemaReader for LiveReader<'_, '_> {
    fn list(&mut self) -> Result<Vec<(String, bool)>, String> {
        list_objects(&mut self.conn.session, &self.namespace, self.supports_schemas)
    }

    fn list_all(&mut self) -> Result<Vec<(String, ObjectKind)>, String> {
        list_all_objects(&mut self.conn.session, &self.namespace, self.supports_schemas)
    }

    fn describe(&mut self, name: &str) -> Result<Option<TableProperties>, String> {
        describe_one(&self.conn.session, &self.namespace, self.supports_schemas, name)
    }

    fn describe_all(&mut self, page: &mut dyn FnMut(Vec<(String, TableProperties)>) -> bool) -> Result<(), String> {
        describe_pages(&mut self.conn.session, &self.namespace, self.supports_schemas, page)
    }
}

fn owner_of(session: &Arc<engine_driver_host::SharedDriverSession>) -> std::sync::MutexGuard<'_, engine_driver_host::DriverSession> {
    session.lock().unwrap()
}

fn exec(conn: &mut Conn<'_>, statements: &[String]) {
    for sql in statements {
        conn.exec(sql).unwrap_or_else(|failure| match failure {
            Failure::Fail(message) | Failure::Skip(message) => panic!("`{sql}`: {message}"),
        });
    }
}

#[test]
#[ignore = "needs TABLEX_TEST_PG_URI"]
fn postgres_dictionary_reads_columns_keys_comments_and_estimates_in_bulk() {
    let Ok(uri) = std::env::var("TABLEX_TEST_PG_URI") else { return eprintln!("skipped: TABLEX_TEST_PG_URI is not set") };
    let ctx = Ctx::load(&dylib("dbengine-postgres", "dbengine_postgres", &["abi-v2"]), &uri, &engine_driver_conformance::fixtures::PostgresFixture).expect("load the driver");
    let guard = ctx.scratch(false).expect("scratch schema");
    let namespace = Namespace { connection: "live".into(), database: guard.scratch.database.clone(), schema: guard.scratch.name.clone() };
    let mut conn = ctx.connect().expect("connect");
    let (customers, orders, recent, daily) = (guard.table("customers"), guard.table("orders"), guard.table("recent"), guard.table("daily"));
    // Twelve tables so that the pages of the schema-wide listing are used (BULK_MIN is 8), two of them the ones the file is about.
    let mut statements = vec![
        format!("CREATE TABLE {customers} (id bigserial PRIMARY KEY, email varchar(120) NOT NULL UNIQUE, name text)"),
        format!("CREATE TABLE {orders} (id bigserial PRIMARY KEY, customer_id bigint NOT NULL REFERENCES {customers} (id) ON DELETE CASCADE, note text DEFAULT 'none')"),
        format!("CREATE INDEX orders_customer_idx ON {orders} (customer_id)"),
        format!("COMMENT ON TABLE {customers} IS 'People who buy | things'"),
        format!("COMMENT ON COLUMN {customers}.email IS 'Login e-mail'"),
        format!("CREATE VIEW {recent} AS SELECT id, email FROM {customers}"),
        format!("CREATE MATERIALIZED VIEW {daily} AS SELECT id, email FROM {customers}"),
        format!("CREATE UNIQUE INDEX daily_id_idx ON {daily} (id)"),
        format!("INSERT INTO {customers} (email) SELECT 'p' || n || '@example.test' FROM generate_series(1, 500) n"),
        format!("ANALYZE {customers}"),
    ];
    statements.extend((0..10).map(|n| format!("CREATE TABLE {} (id integer PRIMARY KEY)", guard.table(&format!("filler_{n}")))));
    exec(&mut conn, &statements);
    let supports_schemas = session_supports_schemas(&conn.session, ConnectionKind::Postgres);
    let stats = stats_sql(ConnectionKind::Postgres, &namespace.database, &namespace.schema).expect("PostgreSQL has a catalog read");
    let rows: Vec<Vec<Option<String>>> = conn.rows(&stats).expect("the catalog read").into_iter().map(|row| row.into_iter().map(|cell| Some(cell).filter(|cell| !cell.is_empty() && cell != "NULL")).collect()).collect();
    let notes = parse_stats(ConnectionKind::Postgres, &rows);
    let mut reader = LiveReader { conn: &mut conn, namespace: namespace.clone(), supports_schemas };
    let listed = reader.list_all().expect("list");
    assert_eq!(listed.len(), 14, "{listed:?}");
    assert!(listed.contains(&("daily".to_owned(), ObjectKind::MaterializedView)), "the materialized view is listed as one: {listed:?}");
    let mut seen = 0;
    let objects = read_objects(&mut reader, &listed, listed.len(), &notes, Include::default(), &AtomicBool::new(false), &mut |done, _| seen = done).expect("read the schema");
    assert_eq!(seen, 14);
    let dictionary = Dictionary {
        connection: "live".into(),
        scope: namespace.label().to_string(),
        generated: "now".into(),
        tool: "tablex test".into(),
        objects,
        labels: super::labels("Schema".into()),
    };
    let text = Format::Markdown.render(&dictionary);
    eprintln!("{text}");
    assert!(text.contains("## `customers`") && text.contains("> People who buy | things"), "the table comment");
    assert!(text.contains("| 2 | `email` | `character varying(120)` | no |  |  | Login e-mail |"), "the column and its comment");
    assert!(text.contains("Rows (estimate): ~500"), "the estimate");
    assert!(text.contains("`orders_customer_idx`") && text.contains("on delete CASCADE"), "the index and the foreign key");
    assert!(text.contains("CREATE VIEW") || text.contains("SELECT customers.id"), "the view's source");
    assert!(text.contains("## `filler_9`"), "every object is in the file");
    let daily_at = text.find("## `daily`").expect("the materialized view is in the file");
    let daily = &text[daily_at..];
    assert!(daily.starts_with("## `daily`\n\n*Materialized view*") && daily.contains("`daily_id_idx`") && daily.contains("**Definition**"), "its columns, index and definition: {daily}");
    assert!(!text.contains("> NULL"), "a table without a comment has none");
}

#[test]
#[ignore = "needs TABLEX_TEST_MONGO_URI"]
fn mongodb_dictionary_samples_the_fields_and_lists_the_indexes() {
    let Ok(uri) = std::env::var("TABLEX_TEST_MONGO_URI") else { return eprintln!("skipped: TABLEX_TEST_MONGO_URI is not set") };
    let handle = engine_driver_host::DriverLoader.load(&dylib("dbengine-mongo", "dbengine_mongo", &["abi-v2"])).expect("load the MongoDB driver");
    let mut session = handle.connect(&serde_json::json!({ "uri": uri, "name": "live" }).to_string()).expect("connect");
    let database = format!("tablex_dictionary_live_{}", std::process::id());
    let write = |session: &mut engine_driver_host::DriverSession, kind: &str, object: Option<&str>, payload: serde_json::Value| {
        session
            .mutate(&engine_driver_api::MutationRequest { operation_id: engine_driver_api::OperationId(1), kind: kind.into(), database: Some(database.clone()), object: object.map(str::to_owned), identity: serde_json::Value::Null, payload })
            .unwrap_or_else(|error| panic!("{kind}: {error}"));
    };
    for id in 0..40 {
        let mut document = serde_json::json!({ "_id": id, "name": format!("n{id}"), "address": { "city": "Hue", "geo": { "lat": 1.5 } }, "tags": ["a", "b"] });
        // `qty` is an int in the first thirty, a double in the next five, and absent in the last five.
        if id < 30 {
            document["qty"] = serde_json::json!({ "$numberInt": id.to_string() });
        } else if id < 35 {
            document["qty"] = serde_json::json!({ "$numberDouble": "2.5" });
        }
        write(&mut session, "insert", Some("items"), document);
    }
    let session = Arc::new(engine_driver_host::SharedDriverSession::new(session));
    let list_request = engine_driver_api::NavigatorRequest { parent: Some(database.clone()), database: Some(database.clone()), payload: Some(serde_json::json!({ "database": database })), cursor: None, limit: 200 };
    let mut source = SessionMongo::new(session.clone(), database.clone(), Some(list_request));
    assert!(source.collections().expect("the collections").contains(&"items".to_owned()), "listed through the session, as the tree does");
    let sample = source.sample("items", 1000, &AtomicBool::new(false)).expect("sample");
    let field: HashMap<&str, (&Vec<&str>, u8)> = sample.fields.iter().map(|field| (field.path.as_str(), (&field.types, field.percent))).collect();
    assert_eq!(sample.documents, 40, "a sample larger than the collection is the collection");
    assert_eq!(field["qty"].1, 88, "35 of 40 documents have qty");
    assert!(field["qty"].0.contains(&"int") && field["qty"].0.contains(&"double"), "{:?}", field["qty"]);
    assert_eq!((field["address.geo.lat"].0.as_slice(), field["address.geo.lat"].1), (["double"].as_slice(), 100));
    assert_eq!(field["tags[]"].0.as_slice(), ["string"]);
    assert_eq!(field["_id"].0.as_slice(), ["int"]);
    // A smaller sample is that many documents.
    assert_eq!(source.sample("items", 7, &AtomicBool::new(false)).expect("a small sample").documents, 7);
    // The validator: none on a plain collection, the whole `options.validator` on one that has it.
    assert_eq!(source.validator("items").expect("validator"), None);
    {
        let owner = session.lock().unwrap();
        let runner = owner.query_runner().expect("runner");
        let create = serde_json::json!({ "operation_id": runner.operation_id().0, "database": database, "command": { "create": "checked", "validator": { "$jsonSchema": { "bsonType": "object", "required": ["name"] } } }, "read_only": false });
        let reply = runner.mongo_command(&create.to_string()).expect("create the collection");
        assert!(reply.contains("\"ok\":true"), "{reply}");
    }
    let validator = source.validator("checked").expect("validator").expect("the collection has one");
    assert!(validator.contains("$jsonSchema") && validator.contains("\"required\"") && validator.contains("\"name\""), "{validator}");
    // A sample larger than a page: one `$sample` of the whole size by the command, and by pages (the driver's 200 a page, drawn again
    // for each) with every document counted once.
    let mut bulk = Vec::new();
    for id in 40..450 {
        bulk.push(id);
    }
    for id in bulk {
        write(&mut owner_of(&session), "insert", Some("items"), serde_json::json!({ "_id": id, "name": format!("n{id}") }));
    }
    let whole = source.sample("items", 450, &AtomicBool::new(false)).expect("a large sample");
    assert_eq!(whole.documents, 450, "one $sample of the requested size");
    source.use_command = false;
    let paged = source.sample("items", 450, &AtomicBool::new(false)).expect("a paged sample");
    assert!(paged.documents > 0 && paged.documents <= 450, "no document twice: {}", paged.documents);
    assert_eq!(paged.fields.iter().find(|field| field.path == "_id").map(|field| field.percent), Some(100));
    let indexes = source.indexes("items").expect("indexes");
    assert!(indexes.iter().any(|index| index.name == "_id_"), "{indexes:?}");
    let mut owner = owner_of(&session);
    write(&mut owner, "drop_database", None, serde_json::Value::Null);
}
