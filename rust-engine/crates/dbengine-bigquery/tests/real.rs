//! The driver against BigQuery itself, signed in with this computer's gcloud (`gcloud auth application-default login`):
//!
//! ```text
//! TABLEX_BIGQUERY_PROJECT=<project> cargo test -p dbengine-bigquery --test real -- --ignored --nocapture
//! ```
//!
//! A project without billing (the sandbox) is enough. Only public data is read, unless `TABLEX_BIGQUERY_WRITE=1`: then a
//! dataset of its own is made and dropped, and rows are changed, which a project without billing refuses (that is checked).
//! Every check is run and all that failed are listed.

use engine_driver_conformance::build_release_dylib;
use engine_driver_conformance::fixtures::BigQueryFixture;
use engine_driver_conformance::harness::{Conn, Ctx, Failure};
use engine_driver_api::{CancelRequest, MutationRequest};
use engine_driver_host::LoaderError;
use serde_json::{json, Value};
use std::path::Path;

const PUBLIC: &str = "bigquery-public-data";

type Cells = Vec<Vec<Option<String>>>;

struct Page {
    types: Vec<String>,
    cells: Cells,
    truncated: bool,
}

/// `code: message` of a refusal.
fn said(error: LoaderError) -> String {
    match error {
        LoaderError::DriverRejected { code, message, .. } => format!("{code}: {message}"),
        other => format!("{other:?}"),
    }
}

struct Real<'a> {
    conn: Conn<'a>,
    project: String,
    failed: Vec<String>,
}

impl Real<'_> {
    fn open(&mut self, kind: &str, database: Option<&str>, sql: &str, offset: u64, limit: u64, extra: Value) -> Result<Page, String> {
        let operation = self.conn.session.begin_operation().map_err(said)?;
        let mut payload = json!({ "sql": sql });
        payload.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let request = json!({"kind": kind, "operation_id": operation.id(), "database": database, "object": null, "offset": offset, "limit": limit, "payload": payload});
        let page = self.conn.session.open_query(&request.to_string()).map_err(said)?;
        let mut cells = vec![vec![None; page.columns.len()]; page.row_count as usize];
        for (row, cells) in cells.iter_mut().enumerate() {
            let fields = self.conn.session.inspect_row(page.page_id, row as u64).map_err(said)?.fields;
            for (cell, field) in cells.iter_mut().zip(fields) {
                *cell = (!field.value.is_null()).then_some(field.display_text);
            }
        }
        Ok(Page { types: page.columns.iter().map(|column| column.data_type.clone()).collect(), cells, truncated: page.flags.truncated })
    }

    fn read(&mut self, sql: &str) -> Result<Page, String> {
        self.open("sql_query", None, sql, 0, 1000, json!({}))
    }

    fn confirmed(&mut self, sql: &str) -> Result<Page, String> {
        self.open("sql_query", None, sql, 0, 1000, json!({"confirmed": true}))
    }

    fn mutate(&mut self, database: Option<&str>, schema: &str, table: &str, payload: Value) -> Result<u64, String> {
        let operation = self.conn.session.begin_operation().map_err(said)?;
        let kind = payload["op"].as_str().unwrap_or("batch").to_owned();
        let request = MutationRequest {
            operation_id: operation.id(),
            kind,
            database: database.map(str::to_owned),
            object: Some(table.into()),
            identity: json!({ "schema": schema }),
            payload,
        };
        self.conn.session.mutate(&request).map(|done| done.affected_rows).map_err(said)
    }

    fn list(&mut self, payload: Value) -> Result<Vec<String>, String> {
        let (mut names, mut cursor) = (Vec::new(), Value::Null);
        loop {
            let page = self
                .conn
                .nav(&json!({"parent": null, "database": payload.get("database"), "payload": payload, "cursor": cursor, "limit": 0}))
                .map_err(said)?;
            names.extend(page.nodes.into_iter().map(|node| node.label));
            match page.next_cursor {
                Some(next) => cursor = next.into(),
                None => return Ok(names),
            }
        }
    }

    /// Notes what went wrong and goes on.
    fn check(&mut self, what: &str, good: impl FnOnce(&mut Self) -> Result<String, String>) {
        let started = std::time::Instant::now();
        match good(self) {
            Ok(note) => eprintln!("ok   {what} [{} ms] {note}", started.elapsed().as_millis()),
            Err(why) => {
                eprintln!("FAIL {what}: {why}");
                self.failed.push(what.to_owned());
            }
        }
    }
}

fn same<T: PartialEq + std::fmt::Debug>(left: T, right: T) -> Result<String, String> {
    if left == right {
        Ok(String::new())
    } else {
        Err(format!("{left:?} is not {right:?}"))
    }
}

fn has(text: &str, parts: &[&str]) -> Result<String, String> {
    match parts.iter().find(|part| !text.contains(**part)) {
        Some(part) => Err(format!("no `{part}` in: {text}")),
        None => Ok(text.chars().take(260).collect()),
    }
}

fn refused<T>(result: Result<T, String>, parts: &[&str]) -> Result<String, String> {
    match result {
        Ok(_) => Err("not refused".into()),
        Err(message) => has(&message, parts),
    }
}

#[test]
#[ignore = "needs TABLEX_BIGQUERY_PROJECT and this computer's gcloud sign-in"]
fn bigquery_itself() {
    let project = std::env::var("TABLEX_BIGQUERY_PROJECT").expect("set TABLEX_BIGQUERY_PROJECT (see the top of this file)");
    let dylib = build_release_dylib(&Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"), "dbengine_bigquery", &[]).expect("build the driver");
    let fixture = BigQueryFixture { project: project.clone(), emulator: false };
    let ctx = Ctx::load_bare(&dylib, &format!("bigquery://{project}?projects={PUBLIC}"), &fixture).expect("load the driver");
    let conn = match ctx.connect() {
        Ok(conn) => conn,
        Err(Failure::Fail(message) | Failure::Skip(message)) => panic!("{message}"),
    };
    let mut real = Real { conn, project: project.clone(), failed: Vec::new() };
    let r = &mut real;

    // The tree.
    r.check("both projects are listed, the own one first", |r| same(r.list(json!({}))?, vec![r.project.clone(), PUBLIC.into()]));
    r.check("every public dataset is listed", |r| {
        let names = r.list(json!({"database": PUBLIC}))?;
        if names.len() > 200 && names.iter().any(|name| name == "samples") { Ok(format!("{} datasets", names.len())) } else { Err(format!("{} datasets", names.len())) }
    });
    r.check("tables and columns of a public dataset", |r| {
        let tables = r.list(json!({"database": PUBLIC, "schema": "samples"}))?;
        if !tables.iter().any(|name| name == "shakespeare") {
            return Err(format!("{tables:?}"));
        }
        same(r.list(json!({"database": PUBLIC, "schema": "samples", "object": "shakespeare"}))?, ["word", "word_count", "corpus", "corpus_date"].map(String::from).to_vec())
    });
    r.check("a public table is described, and read only", |r| {
        let found = r.conn.describe(&json!({"database": PUBLIC, "schema": "samples", "object": "shakespeare"})).map_err(said)?;
        same((&found["insert_rows"], &found["change_rows"]), (&json!(false), &json!(false)))?;
        has(found["ddl"].as_str().unwrap_or("no ddl"), &["CREATE TABLE", "word_count"])
    });

    // Reads.
    r.check("a public table by its full name", |r| {
        let page = r.open("sql_query", None, "SELECT * FROM `bigquery-public-data`.samples.shakespeare", 0, 100, json!({}))?;
        same((page.cells.len(), page.truncated, page.types), (100, true, ["STRING", "INT64", "STRING", "INT64"].map(String::from).to_vec()))
    });
    r.check("a tab in the public project needs no project in its names", |r| {
        let page = r.open("sql_query", Some(PUBLIC), "SELECT COUNT(*) AS n FROM samples.shakespeare", 0, 10, json!({}))?;
        same(page.cells, vec![vec![Some("164656".into())]])
    });
    r.check("a tab in a public dataset needs no dataset either", |r| {
        let page = r.open("sql_query", Some(PUBLIC), "SELECT COUNT(*) AS n FROM shakespeare", 0, 10, json!({"schema": "samples"}))?;
        same(page.cells, vec![vec![Some("164656".into())]])
    });
    r.check("rows past the first 50,000 of a result", |r| {
        let sql = "SELECT n FROM UNNEST(GENERATE_ARRAY(1, 60000)) AS n ORDER BY n";
        r.open("sql_query", None, sql, 0, 500, json!({}))?;
        let page = r.open("sql_query", None, sql, 55_000, 2, json!({}))?;
        same((page.cells, page.truncated), (vec![vec![Some("55001".into())], vec![Some("55002".into())]], true))
    });
    r.check("every type is shown as its value", |r| {
        let page = r.read(
            "SELECT 9223372036854775807 AS i, 1.5e300 AS f, NUMERIC '99999999999999999999999999999.999999999' AS n, \
             BIGNUMERIC '2.000000000000000000000000000001' AS bn, true AS b, 'é' AS s, b'ab' AS y, DATE '2024-01-02' AS d, \
             DATETIME '2024-01-02 03:04:05.123456' AS dt, TIME '03:04:05.5' AS t, TIMESTAMP '2024-01-02 03:04:05.123456+00' AS ts, \
             INTERVAL 1 DAY AS iv, ST_GEOGPOINT(1, 2) AS g, JSON '{\"a\":1}' AS j, [1, 2] AS a, \
             STRUCT(1 AS x, [STRUCT('a' AS y)] AS z) AS o, CAST(NULL AS STRING) AS z, CAST('NaN' AS FLOAT64) AS nan, \
             CAST('-inf' AS FLOAT64) AS inf, [TIMESTAMP '2024-01-02 03:04:05.123456+00'] AS tss, \
             RANGE(DATE '2024-01-01', DATE '2024-02-01') AS rg, b'' AS e",
        )?;
        eprintln!("     {:?}\n     {:?}", page.types, page.cells);
        let cells: Vec<&str> = page.cells[0].iter().map(|cell| cell.as_deref().unwrap_or("NULL")).collect();
        same(
            [&cells[..8], &cells[10..11], &cells[13..17]].concat(),
            ["9223372036854775807", cells[1], "99999999999999999999999999999.999999999", "2.000000000000000000000000000001", "true", "é", "X'6162'", "2024-01-02",
             "2024-01-02T03:04:05.123456Z", "{\"a\":1}", "[1,2]", "{\"x\":1,\"z\":[{\"y\":\"a\"}]}", "NULL"].to_vec(),
        )
    });
    r.check("the filters the app writes", |r| {
        let page = r.read(
            r#"SELECT 'a_b' LIKE 'a\\_b', 'axb' LIKE 'a\\_b', '50%' LIKE '50\\%', 'it\'s' = 'it\'s', CAST(1454 AS STRING) LIKE '%45%',
              JSON_VALUE(TO_JSON(TIMESTAMP '2024-01-02 03:04:05.123456+00')) LIKE '2024-01-02%', JSON_VALUE(TO_JSON(DATE '2024-01-02')) = '2024-01-02',
              JSON_VALUE(TO_JSON(TIME '03:04:05')) LIKE '03:04%', JSON_VALUE(TO_JSON(DATETIME '2024-01-02 03:04:05')) LIKE '2024%',
              TO_JSON_STRING(JSON '{"a":1}') LIKE '%a%', 2 IN UNNEST([1, 2]), FROM_HEX('6162') = b'ab', NUMERIC '1.5' = 1.5, BIGNUMERIC '0.1234567891' > 0"#,
        )?;
        same(page.cells[0].iter().map(|cell| cell.as_deref() == Some("true")).collect::<Vec<_>>(), (0..14).map(|n| n != 1).collect())
    });
    r.check("a script shows its last result", |r| same(r.confirmed("DECLARE x INT64 DEFAULT 2; SELECT 1 AS a; SELECT x * 21 AS b;")?.cells, vec![vec![Some("42".into())]]));
    r.check("information about tables", |r| {
        let page = r.read("SELECT COUNT(*) FROM `bigquery-public-data`.samples.INFORMATION_SCHEMA.TABLES")?;
        Ok(format!("{:?}", page.cells))
    });
    r.check("a wrong column is named", |r| refused(r.read("SELECT nope FROM `bigquery-public-data`.samples.shakespeare"), &["query.failed", "nope"]));
    r.check("a missing table is named", |r| refused(r.read("SELECT 1 FROM `bigquery-public-data`.samples.no_such_table"), &["no_such_table"]));
    r.check("how much a query will read, before it runs", |r| {
        let page = r.open("sql_estimate", None, "SELECT word FROM `bigquery-public-data`.samples.shakespeare", 0, 0, json!({}))?;
        let bytes: u64 = page.cells[0][0].as_deref().unwrap_or("").parse().map_err(|_| format!("{:?}", page.cells))?;
        if bytes > 100_000 { Ok(format!("{:?}", page.cells)) } else { Err(format!("{:?}", page.cells)) }
    });
    r.check("a read that must only read", |r| same(r.open("sql_query", None, "SELECT 1", 0, 10, json!({"read_only": true}))?.cells.len(), 1));

    r.check("a running query is cancelled", |r| {
        let operation = r.conn.session.begin_operation().map_err(said)?;
        let (handle, connection_id, cancel) = (ctx.handle.clone(), operation.connection_id(), CancelRequest { operation_id: operation.id() });
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(2));
            let _ = handle.cancel_operation(connection_id, &cancel);
        });
        // A number of this run: the answer of an earlier one would come from BigQuery's cache at once.
        let run = std::process::id();
        let sql = format!("SELECT COUNT(*) + {run} FROM UNNEST(GENERATE_ARRAY(1, 300000)) AS a, UNNEST(GENERATE_ARRAY(1, 300000)) AS b WHERE MOD(a * b, 7) = 3");
        let request = json!({"kind": "sql_query", "operation_id": operation.id(), "database": null, "object": null, "offset": 0, "limit": 10, "payload": {"sql": sql}});
        let started = std::time::Instant::now();
        let answer = r.conn.session.open_query(&request.to_string()).map_err(said);
        let took = started.elapsed().as_secs();
        if took > 15 {
            return Err(format!("{took} s"));
        }
        match answer {
            Err(message) => has(&message, &["cancel"]),
            Ok(page) if page.flags.cancelled => Ok(String::new()),
            Ok(_) => Err("it ended by itself".into()),
        }
    });

    if std::env::var("TABLEX_BIGQUERY_WRITE").as_deref() != Ok("1") {
        eprintln!("nothing was written: set TABLEX_BIGQUERY_WRITE=1 for the checks that write");
        assert!(real.failed.is_empty(), "{} failed: {:?}", real.failed.len(), real.failed);
        return;
    }

    // Nothing is written to the other project.
    r.check("a change in the public project is refused here", |r| {
        let sql = "CREATE TABLE samples.tablex_no (a INT64)";
        refused(r.open("sql_query", Some(PUBLIC), sql, 0, 10, json!({"confirmed": true})), &["query.unsupported", "only reads"])
    });
    r.check("a row of the public project is not written", |r| {
        refused(r.mutate(Some(PUBLIC), "samples", "shakespeare", json!({"op": "insert", "values": {"word": "x"}})), &["mutation.unsupported"])
    });

    // A dataset of its own.
    let dataset = format!("tablex_try_{}", std::process::id());
    r.check("a dataset is made", |r| r.confirmed(&format!("CREATE SCHEMA {dataset}")).map(|_| String::new()));
    r.check("tables with keys are made", |r| {
        r.confirmed(&format!("CREATE TABLE {dataset}.customers (id INT64 NOT NULL, name STRING, PRIMARY KEY (id) NOT ENFORCED)"))?;
        r.confirmed(&format!(
            "CREATE TABLE {dataset}.orders (id INT64 NOT NULL OPTIONS (description = 'the \"key\"'), customer INT64, total NUMERIC(10, 2) DEFAULT 0, made TIMESTAMP, \
             doc JSON, tags ARRAY<STRING>, PRIMARY KEY (id) NOT ENFORCED, FOREIGN KEY (customer) REFERENCES {dataset}.customers (id) NOT ENFORCED) \
             PARTITION BY TIMESTAMP_TRUNC(made, DAY) CLUSTER BY customer"
        ))?;
        r.confirmed(&format!("CREATE TABLE {dataset}.filled AS SELECT n AS id, CONCAT('row ', CAST(n AS STRING)) AS name FROM UNNEST(GENERATE_ARRAY(1, 5)) AS n"))?;
        r.confirmed(&format!("CREATE VIEW {dataset}.names AS SELECT name FROM {dataset}.filled")).map(|_| String::new())
    });
    r.check("the tree shows them", |r| same(r.list(json!({"database": r.project, "schema": dataset}))?, ["customers", "filled", "names", "orders"].map(String::from).to_vec()));
    r.check("keys, foreign keys and the definition are read", |r| {
        let found = r.conn.describe(&json!({"database": r.project, "schema": dataset, "object": "orders"})).map_err(said)?;
        same((found["columns"][0]["primary_key"].as_bool(), &found["insert_rows"], &found["change_rows"]), (Some(true), &json!(true), &json!(true)))?;
        has(&found["foreign_keys"].to_string(), &["customers", "customer"])?;
        let ddl = found["ddl"].as_str().unwrap_or("no ddl").to_owned();
        eprintln!("     {}", ddl.replace('\n', "\n     "));
        // The definition runs: under another name.
        let copy = ddl.replacen("orders", "orders_copy", 1);
        r.confirmed(&copy).map_err(|why| format!("the definition does not run: {why}"))?;
        has(&ddl, &["PRIMARY KEY", "FOREIGN KEY", "PARTITION BY", "CLUSTER BY"])
    });
    r.check("rows of a view", |r| same(r.read(&format!("SELECT * FROM {dataset}.names ORDER BY name"))?.cells.len(), 5));

    // Rows are changed by a script with a transaction; without billing BigQuery refuses it, with it the rows are changed.
    let changes = [
        ("insert", json!({"op": "insert", "values": {"id": 1, "name": "a"}})),
        ("update", json!({"op": "update", "key": {"id": 1}, "values": {"name": "b"}})),
        ("delete", json!({"op": "delete", "key": {"id": 1}})),
    ];
    for (what, change) in changes {
        r.check(&format!("{what} of a row"), |r| match r.mutate(None, &dataset, "customers", change) {
            Ok(rows) => same(rows, 1).map(|_| "made (the project has billing)".into()),
            Err(message) if message.to_lowercase().contains("billing") => Ok(format!("BigQuery says: {message}")),
            Err(message) => Err(message),
        });
    }

    r.check("the dataset is dropped", |r| r.confirmed(&format!("DROP SCHEMA {dataset} CASCADE")).map(|_| String::new()));
    assert!(real.failed.is_empty(), "{} failed: {:?}", real.failed.len(), real.failed);
}
