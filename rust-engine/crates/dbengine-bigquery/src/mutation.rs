//! Row changes by the declared primary key (`engine_driver_api::sql`), as one job.
//!
//! * BigQuery does not enforce a primary key, so an `update` or `delete` is checked as it runs: the changes are a script in
//!   a transaction, and a change that touched no row or more than one (`@@row_count`) rolls all of it back.
//! * Values are query parameters of the column's own type; a value the type cannot hold is refused before anything is sent.
//! * `update` and `delete` name every primary key column in `key`; any other key column is compared too (`null` is
//!   `IS NULL`). A table without a primary key is not edited, and a generated column is not written.
//! * A batch is one request: all of it or nothing. A write that got no answer is `mutation.commit_unknown`.

use crate::api::{job_error, Area};
use crate::catalog;
use crate::dialect::{push_ident, qualified};
use crate::job::{self, WriteError};
use crate::query::query_fields;
use crate::types::Ty;
use crate::Connection;
use engine_driver_kit::api::sql::{codes, SqlBatch, SqlRowChange, SqlRowOp, SqlTableIdentity};
use engine_driver_kit::api::MutationRequest;
use engine_driver_kit::{BackendError, MutationOutcome, OperationGuard};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

/// What one request may hold: the text of a query, its parameters, and the whole of it.
const MAX_SQL: usize = 1_000_000;
const MAX_PARAMETERS: usize = 10_000;
const MAX_REQUEST: usize = 10_000_000;
/// What the script raises, with the number of the change behind it.
const NO_ROW: &str = "tablex:none:";
const MANY_ROWS: &str = "tablex:many:";

fn bad_request(message: impl Into<String>) -> BackendError {
    BackendError::with_code(codes::MUTATION_BAD_REQUEST, message)
}

/// A column of the target table.
#[derive(Debug, Clone)]
pub(crate) struct Target {
    ty: Ty,
    generated: bool,
}

pub(crate) struct Table {
    name: String,
    qualified: String,
    columns: HashMap<String, Target>,
    key: Vec<String>,
}

impl Table {
    /// From the `Table` resource; only a table with a primary key is edited.
    fn of(qualified: String, name: &str, resource: &Value) -> Result<Self, BackendError> {
        let unsupported = |why: &str| {
            Err(BackendError::with_code(codes::MUTATION_UNSUPPORTED, format!("`{name}` {why}: change it with a statement")))
        };
        if resource["type"].as_str().is_some_and(|kind| kind != "TABLE") {
            return unsupported("is not a table of its own (a view, an external table or a snapshot), so a row cannot be edited");
        }
        let key = catalog::primary_key(resource);
        if key.is_empty() {
            return unsupported("has no primary key, so a row cannot be named");
        }
        let columns = catalog::fields(resource)
            .iter()
            .map(|field| {
                let column = field["name"].as_str().unwrap_or_default().to_owned();
                (column, Target { ty: Ty::of(field), generated: field["generatedColumn"].is_object() })
            })
            .collect();
        Ok(Self { name: name.to_owned(), qualified, columns, key })
    }

    fn column(&self, name: &str) -> Result<&Target, BackendError> {
        self.columns.get(name).ok_or_else(|| bad_request(format!("`{}` has no column `{name}`", self.name)))
    }

    fn writable(&self, name: &str) -> Result<&Target, BackendError> {
        let column = self.column(name)?;
        if column.generated {
            return Err(BackendError::with_code(
                codes::MUTATION_VALUE_NOT_EDITABLE,
                format!("column `{name}` is generated: the database computes it"),
            ));
        }
        Ok(column)
    }
}

/// A script being built: its text and its parameters.
#[derive(Default)]
pub(crate) struct Script {
    sql: String,
    params: Vec<Value>,
}

impl Script {
    /// Adds the value as a parameter and writes it in the statement.
    fn bind(&mut self, name: &str, column: &Target, value: &Value) -> Result<(), BackendError> {
        if value.is_null() {
            self.sql.push_str("NULL");
            return Ok(());
        }
        let param = column.ty.param().ok_or_else(|| {
            BackendError::with_code(codes::MUTATION_VALUE_NOT_EDITABLE, format!("column `{name}`: a value of its type cannot be written"))
        })?;
        let encoded = column
            .ty
            .encode(value)
            .map_err(|reason| BackendError::with_code(codes::MUTATION_INVALID_VALUE, format!("column `{name}`: {reason}")))?;
        let parameter = format!("p{}", self.params.len() + 1);
        self.sql.push_str(param.before);
        self.sql.push('@');
        self.sql.push_str(&parameter);
        self.sql.push_str(&param.after);
        self.params.push(json!({ "name": parameter, "parameterType": param.kind, "parameterValue": encoded }));
        Ok(())
    }

    /// ` WHERE k = .. AND ..`: every primary key column, and whatever else the key names.
    fn predicate(&mut self, table: &Table, key: &Map<String, Value>) -> Result<(), BackendError> {
        if let Some(missing) = table.key.iter().find(|column| !key.contains_key(*column)) {
            return Err(bad_request(format!("the key does not name the primary key column `{missing}`")));
        }
        // The primary key first, in its own order, so that one change always makes one statement.
        let mut names: Vec<&String> = key.keys().filter(|name| !table.key.contains(name)).collect();
        names.sort();
        for (index, name) in table.key.iter().chain(names).enumerate() {
            self.sql.push_str(if index == 0 { " WHERE " } else { " AND " });
            let column = table.column(name)?;
            if matches!(column.ty, Ty::Json | Ty::Geography | Ty::Array(_) | Ty::Struct(_) | Ty::Other(_)) {
                return Err(bad_request(format!("column `{name}` cannot be compared, so it cannot be part of a key")));
            }
            let value = &key[name.as_str()];
            let nan = column.ty == Ty::Float64
                && !value.is_null()
                && column.ty.encode(value).is_ok_and(|encoded| encoded["value"] == "NaN");
            let mut ident = String::new();
            push_ident(&mut ident, name);
            if value.is_null() {
                self.sql.push_str(&ident);
                self.sql.push_str(" IS NULL");
            } else if nan {
                // NaN is not equal to itself.
                self.sql.push_str(&format!("IS_NAN({ident})"));
            } else {
                self.sql.push_str(&ident);
                self.sql.push_str(" = ");
                self.bind(name, column, value)?;
            }
        }
        Ok(())
    }

    /// One change as a statement ending in `;`.
    fn statement(&mut self, table: &Table, change: &SqlRowChange) -> Result<(), BackendError> {
        // In name order: the same change gives the same statement.
        let by_name = |map: &Map<String, Value>| {
            let mut entries: Vec<(String, Value)> = map.iter().map(|(name, value)| (name.clone(), value.clone())).collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            entries
        };
        match change.op {
            SqlRowOp::Insert => {
                if change.values.is_empty() {
                    return Err(BackendError::with_code(codes::MUTATION_UNSUPPORTED, "an insert needs at least one value"));
                }
                let values = by_name(&change.values);
                self.sql.push_str(&format!("INSERT INTO {} (", table.qualified));
                for (index, (name, _)) in values.iter().enumerate() {
                    if index > 0 {
                        self.sql.push_str(", ");
                    }
                    push_ident(&mut self.sql, name);
                }
                self.sql.push_str(") VALUES (");
                for (index, (name, value)) in values.iter().enumerate() {
                    if index > 0 {
                        self.sql.push_str(", ");
                    }
                    self.bind(name, table.writable(name)?, value)?;
                }
                self.sql.push(')');
            }
            SqlRowOp::Update => {
                if change.values.is_empty() {
                    return Err(bad_request("nothing to update: values is empty"));
                }
                self.sql.push_str(&format!("UPDATE {} SET ", table.qualified));
                for (index, (name, value)) in by_name(&change.values).iter().enumerate() {
                    if index > 0 {
                        self.sql.push_str(", ");
                    }
                    let column = table.writable(name)?;
                    push_ident(&mut self.sql, name);
                    self.sql.push_str(" = ");
                    self.bind(name, column, value)?;
                }
                self.predicate(table, &change.key)?;
            }
            SqlRowOp::Delete => {
                self.sql.push_str(&format!("DELETE FROM {}", table.qualified));
                self.predicate(table, &change.key)?;
            }
        }
        self.sql.push(';');
        Ok(())
    }
}

fn too_large() -> BackendError {
    bad_request("these changes are more than one BigQuery request holds: apply fewer at a time")
}

/// The script that makes `changes`, all or nothing. A lone insert is atomic as it is.
pub(crate) fn script(table: &Table, changes: &[SqlRowChange], batch: bool) -> Result<Script, BackendError> {
    let transaction = !matches!(changes, [only] if only.op == SqlRowOp::Insert);
    let mut script = Script::default();
    if transaction {
        script.sql.push_str("BEGIN TRANSACTION;\n");
    }
    for (index, change) in changes.iter().enumerate() {
        script.statement(table, change).map_err(|mut error| {
            if batch {
                error.message = format!("change {index}: {}", error.message);
            }
            error
        })?;
        if change.op != SqlRowOp::Insert {
            script.sql.push_str(&format!(
                "\nIF IFNULL(@@row_count, 0) = 0 THEN ROLLBACK TRANSACTION; RAISE USING MESSAGE = '{NO_ROW}{index}';\n\
                 ELSEIF @@row_count != 1 THEN ROLLBACK TRANSACTION; RAISE USING MESSAGE = '{MANY_ROWS}{index}';\n\
                 END IF;"
            ));
        }
        script.sql.push('\n');
        if script.sql.len() > MAX_SQL || script.params.len() > MAX_PARAMETERS {
            return Err(too_large());
        }
    }
    if transaction {
        script.sql.push_str("COMMIT TRANSACTION;");
    }
    Ok(script)
}

/// The changes of a request (no network).
fn changes(request: &MutationRequest) -> Result<Vec<SqlRowChange>, BackendError> {
    match request.kind.as_str() {
        "insert" | "update" | "delete" => {
            let change: SqlRowChange = serde_json::from_value(request.payload.clone())
                .map_err(|error| bad_request(format!("payload is not a SqlRowChange: {error}")))?;
            if change.op.kind() != request.kind {
                return Err(bad_request(format!("op `{}` does not match the mutation kind `{}`", change.op.kind(), request.kind)));
            }
            Ok(vec![change])
        }
        "batch" => {
            let batch: SqlBatch = serde_json::from_value(request.payload.clone())
                .map_err(|error| bad_request(format!("payload is not a SqlBatch: {error}")))?;
            if batch.changes.is_empty() {
                return Err(bad_request("the batch has no changes"));
            }
            Ok(batch.changes)
        }
        other => Err(BackendError::with_code(codes::MUTATION_UNSUPPORTED, format!("unsupported mutation kind `{other}`"))),
    }
}

/// Why the job of the changes failed, from its `errorResult`.
fn failure(error: &Value, batch: bool) -> BackendError {
    let error = job_error(error);
    let raised = |marker: &str| {
        let after = &error.message[error.message.find(marker)? + marker.len()..];
        let index: String = after.chars().take_while(char::is_ascii_digit).collect();
        Some(if batch { format!("change {index}: ") } else { String::new() })
    };
    if let Some(at) = raised(NO_ROW) {
        return BackendError::with_code(
            codes::MUTATION_NO_ROWS_AFFECTED,
            format!("{at}no row has this key any more: reload the table. Nothing was changed"),
        );
    }
    if let Some(at) = raised(MANY_ROWS) {
        return BackendError::with_code(
            codes::MUTATION_IDENTITY_NOT_UNIQUE,
            format!("{at}the key matches more than one row (BigQuery does not enforce a primary key). Nothing was changed"),
        );
    }
    if error.reason == "stopped" {
        return Area::Mutation.error("interrupted", format!("the job was stopped; nothing was changed: {}", error.message)).retryable();
    }
    let failed = Area::Mutation.error("failed", format!("{}; nothing was changed", error.sentence()));
    // Another transaction was changing the table.
    match error.message.contains("concurrent update") {
        true => failed.retryable(),
        false => failed,
    }
}

pub(crate) fn mutate(
    connection: &Connection,
    request: &MutationRequest,
    operation: &mut OperationGuard<'_>,
) -> Result<MutationOutcome, BackendError> {
    let changes = changes(request)?;
    let identity: SqlTableIdentity = match &request.identity {
        Value::Null => SqlTableIdentity::default(),
        identity => serde_json::from_value(identity.clone())
            .map_err(|error| bad_request(format!("identity is not a SqlTableIdentity: {error}")))?,
    };
    let name = request.object.as_deref().filter(|name| !name.is_empty()).ok_or_else(|| bad_request("missing table (object)"))?;
    let project = &connection.api.project;
    if request.database.as_deref().is_some_and(|database| !database.is_empty() && database != project) {
        return Err(bad_request("a BigQuery connection is one project"));
    }
    let dataset = identity.schema.filter(|schema| !schema.is_empty()).or_else(|| connection.dataset.clone());
    let dataset = dataset.ok_or_else(|| bad_request("missing dataset (schema)"))?;
    connection.check_open(Area::Mutation)?;
    let guard = connection.lock(Area::Mutation)?;
    let active = operation.activate(guard)?;
    let cancelled = || active.cancel_requested();
    let nothing_sent = || Area::Mutation.error("cancelled", "operation cancelled; nothing was changed");
    let resource = connection
        .api
        .read(&catalog::table_path(&dataset, name), catalog::TIMEOUT, &cancelled)
        .map_err(|error| match error.cancelled() {
            true => nothing_sent(),
            false => error.into_backend(Area::Mutation),
        })?;
    let table = Table::of(qualified(&[project, &dataset, name]), name, &resource)?;
    let batch = request.kind == "batch";
    // Every change is checked before anything is sent.
    let script = script(&table, &changes, batch)?;
    let mut query = query_fields(connection, &script.sql, None);
    if !script.params.is_empty() {
        query["parameterMode"] = "NAMED".into();
        query["queryParameters"] = script.params.into();
    }
    // The parameters' values are the request's, not the text's.
    if query.to_string().len() > MAX_REQUEST {
        return Err(too_large());
    }
    if cancelled() {
        return Err(nothing_sent());
    }
    let done = job::write(&connection.api, query, &cancelled).map_err(|error| match error {
        WriteError::NotRun(error) if error.cancelled() => nothing_sent(),
        WriteError::NotRun(error) => error.into_backend(Area::Mutation),
        WriteError::Unknown { job, reason } => BackendError::with_code(
            codes::MUTATION_COMMIT_UNKNOWN,
            format!("the changes were sent and may or may not have been applied (job {job}): {reason}"),
        ),
    })?;
    match &done["status"]["errorResult"] {
        Value::Null => Ok(MutationOutcome::new(changes.len() as u64)),
        error => Err(failure(error, batch)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_driver_kit::api::OperationId;

    fn table(columns: &[(&str, &str)], key: &[&str]) -> Table {
        let fields: Vec<Value> = columns.iter().map(|(name, kind)| json!({ "name": name, "type": kind })).collect();
        let resource = json!({"type": "TABLE", "schema": {"fields": fields}, "tableConstraints": {"primaryKey": {"columns": key}}});
        Table::of(qualified(&["p", "d", "t"]), "t", &resource).unwrap()
    }

    fn changes_of(values: Value) -> Vec<SqlRowChange> {
        serde_json::from_value(values).unwrap()
    }

    const COLUMNS: [(&str, &str); 4] = [("id", "INTEGER"), ("part", "STRING"), ("score", "FLOAT"), ("doc", "JSON")];

    #[test]
    fn changes_are_a_transaction_that_checks_every_row_count() {
        let table = table(&COLUMNS, &["id", "part"]);
        let changes = changes_of(json!([
            {"op": "update", "key": {"part": "a", "id": 7, "score": "NaN"}, "values": {"score": "1.5", "doc": "{\"a\":1}"}},
            {"op": "insert", "values": {"part": "x", "id": 1, "score": null}},
            {"op": "delete", "key": {"id": "8", "part": null}},
        ]));
        let built = script(&table, &changes, true).unwrap();
        let check = |index: u8| {
            format!(
                "IF IFNULL(@@row_count, 0) = 0 THEN ROLLBACK TRANSACTION; RAISE USING MESSAGE = 'tablex:none:{index}';\n\
                 ELSEIF @@row_count != 1 THEN ROLLBACK TRANSACTION; RAISE USING MESSAGE = 'tablex:many:{index}';\nEND IF;\n"
            )
        };
        assert_eq!(
            built.sql,
            format!(
                "BEGIN TRANSACTION;\n\
                 UPDATE `p`.`d`.`t` SET `doc` = PARSE_JSON(@p1), `score` = @p2 WHERE `id` = @p3 AND `part` = @p4 AND IS_NAN(`score`);\n{}\
                 INSERT INTO `p`.`d`.`t` (`id`, `part`, `score`) VALUES (@p5, @p6, NULL);\n\
                 DELETE FROM `p`.`d`.`t` WHERE `id` = @p7 AND `part` IS NULL;\n{}COMMIT TRANSACTION;",
                check(0),
                check(2)
            )
        );
        assert_eq!(
            built.params[2],
            json!({"name": "p3", "parameterType": {"type": "INT64"}, "parameterValue": {"value": "7"}})
        );
        assert_eq!(built.params[0]["parameterType"]["type"], "STRING");
        assert_eq!(built.params.len(), 7);
        // Atomic without a transaction.
        let insert = changes_of(json!([{"op": "insert", "values": {"id": 1}}]));
        assert_eq!(script(&table, &insert, false).unwrap().sql, "INSERT INTO `p`.`d`.`t` (`id`) VALUES (@p1);\n");
    }

    #[test]
    fn a_value_never_reaches_the_text() {
        let table = table(&COLUMNS, &["part"]);
        let nasty = "x'; DROP TABLE t; --";
        let changes = changes_of(json!([{"op": "update", "key": {"part": nasty}, "values": {"id": null, "doc": nasty}}]));
        let built = script(&table, &changes, false).unwrap();
        assert!(!built.sql.contains("DROP TABLE"), "{}", built.sql);
        assert_eq!(built.params[0]["parameterValue"]["value"], nasty);
    }

    #[test]
    fn a_change_that_cannot_be_made_safely_is_refused() {
        let table_of = table(&COLUMNS, &["id", "part"]);
        let code = |change: Value| {
            script(&table_of, &changes_of(json!([change])), false).err().expect("refused").code.unwrap().into_owned()
        };
        assert_eq!(code(json!({"op": "delete", "key": {"id": 1}})), "mutation.bad_request", "half a primary key");
        assert_eq!(code(json!({"op": "delete", "key": {"id": 1, "part": "a", "doc": "{}"}})), "mutation.bad_request");
        assert_eq!(code(json!({"op": "delete", "key": {"id": 1, "part": "a", "nope": 1}})), "mutation.bad_request");
        assert_eq!(code(json!({"op": "insert", "values": {"id": "x"}})), "mutation.invalid_value");
        assert_eq!(code(json!({"op": "insert", "values": {}})), "mutation.unsupported");
        assert_eq!(code(json!({"op": "update", "key": {"id": 1, "part": "a"}, "values": {}})), "mutation.bad_request");
        let refused = |resource: Value| Table::of("`t`".into(), "t", &resource).err().expect("refused").code.unwrap().into_owned();
        assert_eq!(refused(json!({"type": "TABLE"})), "mutation.unsupported");
        assert_eq!(refused(json!({"type": "VIEW", "tableConstraints": {"primaryKey": {"columns": ["id"]}}})), "mutation.unsupported");
        let generated = Table::of("`t`".into(), "t", &json!({"type": "TABLE",
            "schema": {"fields": [{"name": "id", "type": "INTEGER", "generatedColumn": {}}]},
            "tableConstraints": {"primaryKey": {"columns": ["id"]}}}))
        .unwrap();
        let error = script(&generated, &changes_of(json!([{"op": "insert", "values": {"id": 1}}])), false).err().unwrap();
        assert_eq!(error.code.as_deref(), Some("mutation.value_not_editable"));
    }

    /// The emulator's `tables.get` keeps no primary key, so no change reaches it through the driver: the script itself is
    /// sent to it here. (It ignores the `IF`s, so the row checks are not tried there.)
    #[test]
    #[ignore = "needs TABLEX_BIGQUERY_ENDPOINT (the emulator)"]
    fn the_emulator_takes_the_script_of_changes() {
        let endpoint = std::env::var("TABLEX_BIGQUERY_ENDPOINT").expect("set TABLEX_BIGQUERY_ENDPOINT");
        let kit = crate::testing::Kit::connect(&format!("bigquery://tablex-test/demo?endpoint={endpoint}")).expect("connect");
        let name = format!("tx_script_{}", std::process::id() % 100_000);
        kit.query(&format!("CREATE TABLE demo.{name} (id INT64 NOT NULL, part STRING, score FLOAT64, doc JSON)")).expect("table");
        let fields: Vec<Value> = COLUMNS.iter().map(|(name, kind)| json!({ "name": name, "type": kind })).collect();
        let resource = json!({"type": "TABLE", "schema": {"fields": fields}, "tableConstraints": {"primaryKey": {"columns": ["id"]}}});
        let table = Table::of(qualified(&["tablex-test", "demo", &name]), &name, &resource).unwrap();
        let api = std::sync::Arc::new(crate::api::Api::new(&endpoint, "tablex-test".into(), None, None));
        for changes in [
            json!([{"op": "insert", "values": {"id": 1, "part": "a", "score": "1.5", "doc": "{\"a\":1}"}}]),
            json!([{"op": "insert", "values": {"id": 2, "part": "b"}}, {"op": "update", "key": {"id": 1}, "values": {"part": "z"}},
                {"op": "delete", "key": {"id": 2}}]),
        ] {
            let built = script(&table, &changes_of(changes), true).unwrap();
            let query = json!({"query": built.sql, "useLegacySql": false, "parameterMode": "NAMED", "queryParameters": built.params});
            let done = job::write(&api, query, &|| false).unwrap_or_else(|error| panic!("{error:?}"));
            assert_eq!(done["status"]["errorResult"], Value::Null, "{done}");
        }
        let grid = kit.query(&format!("SELECT id, part, score FROM demo.{name} ORDER BY id")).expect("read");
        assert_eq!(grid.rows, [[Some("1".to_owned()), Some("z".into()), Some("1.5".into())]]);
        let drop = json!({"payload": {"sql": format!("DROP TABLE demo.{name}"), "confirmed": true}});
        kit.request(kit.operation(), drop).expect("dropped");
    }

    #[test]
    fn a_request_is_read_before_anything_is_sent() {
        let request = |kind: &str, payload: Value| MutationRequest {
            operation_id: OperationId(1),
            kind: kind.into(),
            database: None,
            object: Some("t".into()),
            identity: Value::Null,
            payload,
        };
        assert_eq!(changes(&request("delete", json!({"op": "delete", "key": {"a": 1}}))).unwrap().len(), 1);
        for (kind, payload) in [("update", json!({"op": "delete", "key": {}})), ("batch", json!({"changes": []})), ("truncate", json!({}))] {
            assert!(changes(&request(kind, payload)).is_err(), "{kind}");
        }
    }
}
