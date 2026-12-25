//! Row changes by the whole primary key (`engine_driver_api::sql`), in one read-write transaction.
//!
//! * Values are typed parameters of the column's own type (from the table's `SELECT *` metadata);
//!   a value the type cannot hold is refused before anything is sent.
//! * `update` and `delete` name every primary key column in `key`; any other key column is compared
//!   too (`null` is `IS NULL`). Each change must change exactly one row, else nothing is kept.
//! * A generated column cannot be written. A table with an empty primary key (it holds one row)
//!   cannot be edited by key.
//! * Changes go in `executeBatchDml` calls; a commit that may or may not have happened is
//!   `mutation.commit_unknown`. No inserted keys are reported.

use crate::api::Area;
use crate::catalog;
use crate::dialect::Dialect;
use crate::txn::{self, Stop, TxnError};
use crate::types::Ty;
use crate::Connection;
use engine_driver_kit::api::sql::{codes, SqlBatch, SqlRowChange, SqlRowOp, SqlTableIdentity};
use engine_driver_kit::api::MutationRequest;
use engine_driver_kit::{BackendError, MutationOutcome, OperationGuard};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

/// Statements of one `executeBatchDml`, and about how many bytes of them.
const BATCH_STATEMENTS: usize = 500;
const BATCH_BYTES: usize = 4 * 1024 * 1024;

fn bad_request(message: impl Into<String>) -> BackendError {
    BackendError::with_code(codes::MUTATION_BAD_REQUEST, message)
}

/// A column of the target table.
#[derive(Debug, Clone)]
pub(crate) struct Target {
    ty: Ty,
    /// The `Type` as the server wrote it: the parameter's type.
    param: Value,
    generated: bool,
}

pub(crate) struct Table {
    name: String,
    qualified: String,
    columns: HashMap<String, Target>,
    key: Vec<String>,
}

impl Table {
    fn column(&self, name: &str) -> Result<&Target, BackendError> {
        self.columns.get(name).ok_or_else(|| bad_request(format!("`{}` has no column `{name}`", self.name)))
    }
}

/// A statement being built: its text and its parameters.
struct Dml {
    dialect: Dialect,
    sql: String,
    params: Map<String, Value>,
    types: Map<String, Value>,
}

impl Dml {
    fn new(dialect: Dialect, sql: String) -> Self {
        Self { dialect, sql, params: Map::new(), types: Map::new() }
    }

    /// Adds the value as a parameter and writes its placeholder.
    fn bind(&mut self, name: &str, column: &Target, value: &Value) -> Result<(), BackendError> {
        let param = match value {
            Value::Null => Value::Null,
            _ if !column.ty.writable() => {
                return Err(BackendError::with_code(
                    codes::MUTATION_VALUE_NOT_EDITABLE,
                    format!("column `{name}`: a value of its type cannot be written"),
                ))
            }
            value => column
                .ty
                .encode(value)
                .map_err(|reason| BackendError::with_code(codes::MUTATION_INVALID_VALUE, format!("column `{name}`: {reason}")))?,
        };
        let number = self.params.len() + 1;
        self.sql.push_str(&self.dialect.placeholder(number));
        self.params.insert(format!("p{number}"), param);
        self.types.insert(format!("p{number}"), column.param.clone());
        Ok(())
    }

    fn finish(self) -> Value {
        match self.params.is_empty() {
            true => json!({ "sql": self.sql }),
            false => json!({ "sql": self.sql, "params": self.params, "paramTypes": self.types }),
        }
    }

    /// ` WHERE k = .. AND ..`: every primary key column, and whatever else the key names.
    fn predicate(&mut self, table: &Table, key: &Map<String, Value>) -> Result<(), BackendError> {
        if table.key.is_empty() {
            return Err(BackendError::with_code(
                codes::MUTATION_UNSUPPORTED,
                format!(
                    "`{}` has no primary key column (a view, or a table with an empty primary key), so a row cannot be named: \
                     change it with a statement",
                    table.name
                ),
            ));
        }
        if let Some(missing) = table.key.iter().find(|column| !key.contains_key(*column)) {
            return Err(bad_request(format!("the key does not name the primary key column `{missing}`")));
        }
        // The primary key first, in its own order, so that one change always makes one statement.
        let mut names: Vec<&String> = key.keys().filter(|name| !table.key.contains(name)).collect();
        names.sort();
        for (index, name) in table.key.iter().chain(names).enumerate() {
            self.sql.push_str(if index == 0 { " WHERE " } else { " AND " });
            let column = table.column(name)?;
            if matches!(column.ty, Ty::Json | Ty::Array(_) | Ty::Struct(_) | Ty::Other(_)) {
                return Err(bad_request(format!("column `{name}` cannot be compared, so it cannot be part of a key")));
            }
            let value = &key[name.as_str()];
            let nan = self.dialect == Dialect::Google
                && matches!(column.ty, Ty::Float64 | Ty::Float32)
                && column.ty.encode(value).is_ok_and(|encoded| encoded == "NaN");
            let mut ident = String::new();
            self.dialect.push_ident(&mut ident, name);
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
}

/// The entries of `map` in name order: the same change gives the same statement.
fn by_name(map: &Map<String, Value>) -> Vec<(&String, &Value)> {
    let mut entries: Vec<_> = map.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    entries
}

fn writable<'a>(table: &'a Table, name: &str) -> Result<&'a Target, BackendError> {
    let column = table.column(name)?;
    if column.generated {
        return Err(BackendError::with_code(
            codes::MUTATION_VALUE_NOT_EDITABLE,
            format!("column `{name}` is generated: the database computes it"),
        ));
    }
    Ok(column)
}

/// The statement of one change, or why it cannot be made.
pub(crate) fn statement(dialect: Dialect, table: &Table, change: &SqlRowChange) -> Result<Value, BackendError> {
    let mut dml = Dml::new(dialect, String::new());
    match change.op {
        SqlRowOp::Insert => {
            if change.values.is_empty() {
                return Err(BackendError::with_code(codes::MUTATION_UNSUPPORTED, "an insert needs at least one value"));
            }
            let values = by_name(&change.values);
            dml.sql = format!("INSERT INTO {} (", table.qualified);
            for (index, (name, _)) in values.iter().enumerate() {
                if index > 0 {
                    dml.sql.push_str(", ");
                }
                dialect.push_ident(&mut dml.sql, name);
            }
            dml.sql.push_str(") VALUES (");
            for (index, (name, value)) in values.into_iter().enumerate() {
                if index > 0 {
                    dml.sql.push_str(", ");
                }
                dml.bind(name, writable(table, name)?, value)?;
            }
            dml.sql.push(')');
        }
        SqlRowOp::Update => {
            if change.values.is_empty() {
                return Err(bad_request("nothing to update: values is empty"));
            }
            dml.sql = format!("UPDATE {} SET ", table.qualified);
            for (index, (name, value)) in by_name(&change.values).into_iter().enumerate() {
                if index > 0 {
                    dml.sql.push_str(", ");
                }
                let column = writable(table, name)?;
                dialect.push_ident(&mut dml.sql, name);
                dml.sql.push_str(" = ");
                dml.bind(name, column, value)?;
            }
            dml.predicate(table, &change.key)?;
        }
        SqlRowOp::Delete => {
            dml.sql = format!("DELETE FROM {}", table.qualified);
            dml.predicate(table, &change.key)?;
        }
    }
    Ok(dml.finish())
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

/// What the database says the table is.
fn target(connection: &Connection, schema: &str, name: &str, cancelled: &dyn Fn() -> bool) -> Result<Table, BackendError> {
    let dialect = connection.dialect;
    let qualified = dialect.qualified(schema, name);
    let request = json!({ "sql": format!("SELECT * FROM {qualified} LIMIT 0"),
        "transaction": { "singleUse": { "readOnly": { "strong": true } } } });
    let api = &connection.api;
    let metadata = api
        .in_session(cancelled, |session| api.execute(session, &request, cancelled))
        .and_then(|mut stream| {
            while stream.next(cancelled)?.is_some() {}
            Ok(stream.summary().metadata.clone())
        })
        .map_err(|error| error.into_backend(Area::Mutation))?;
    let key = catalog::primary_key(connection, Area::Mutation, schema, name)?;
    let described = catalog::columns(connection, Area::Mutation, schema, name, &key)?;
    let fields: &[Value] = metadata["rowType"]["fields"].as_array().map_or(&[], Vec::as_slice);
    // The statement found the table; the catalog matches names as it spells them.
    if described.is_empty() && !fields.is_empty() {
        return Err(bad_request(format!("name `{name}` exactly as the database spells it, with its schema")));
    }
    let columns = fields
        .iter()
        .map(|field| {
            let column = field["name"].as_str().unwrap_or_default().to_owned();
            let generated = described.iter().any(|other| other.name == column && other.is_generated == Some(true));
            (column, Target { ty: Ty::parse(&field["type"]), param: field["type"].clone(), generated })
        })
        .collect();
    Ok(Table { name: name.to_owned(), qualified, columns, key: key.into_iter().map(|(column, _)| column).collect() })
}

/// Runs the statements in batches and checks that each changed one row. `failed` is left with the
/// index of the change that stopped it.
fn apply(txn: &mut txn::Txn<'_>, statements: &[Value], failed: &mut Option<usize>) -> Result<(), Stop> {
    let mut start = 0;
    while start < statements.len() {
        let mut end = start;
        let mut bytes = 0;
        while end < statements.len() && end - start < BATCH_STATEMENTS && (end == start || bytes < BATCH_BYTES) {
            bytes += statements[end].to_string().len();
            end += 1;
        }
        let (counts, error) = txn.batch(&statements[start..end])?;
        for (offset, count) in counts.iter().enumerate() {
            *failed = Some(start + offset);
            match count {
                1 => {}
                0 => {
                    return Err(Stop::Refused(BackendError::with_code(
                        codes::MUTATION_NO_ROWS_AFFECTED,
                        "no row has this key any more: reload the table. Nothing was changed",
                    )))
                }
                many => {
                    return Err(Stop::Refused(BackendError::with_code(
                        codes::MUTATION_IDENTITY_NOT_UNIQUE,
                        format!("the key matches {many} rows, not one. Nothing was changed"),
                    )))
                }
            }
        }
        if let Some(error) = error {
            *failed = Some(start + counts.len());
            return Err(Stop::Api(error));
        }
        start = end;
    }
    *failed = None;
    Ok(())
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
    if request.database.as_deref().is_some_and(|database| !database.is_empty() && database != connection.database) {
        return Err(bad_request("a Spanner connection is one database"));
    }
    let schema = identity.schema.unwrap_or_else(|| connection.dialect.default_schema().to_owned());
    connection.check_open(Area::Mutation)?;
    let guard = connection.lock(Area::Mutation)?;
    let active = operation.activate(guard)?;
    let cancelled = || active.cancel_requested();
    let table = target(connection, &schema, name, &cancelled)?;
    let batch = request.kind == "batch";
    let at = |index: usize, mut error: BackendError| {
        if batch {
            error.message = format!("change {index}: {}", error.message);
        }
        error
    };
    // Every change is checked before the first is sent.
    let statements = changes
        .iter()
        .enumerate()
        .map(|(index, change)| statement(connection.dialect, &table, change).map_err(|error| at(index, error)))
        .collect::<Result<Vec<_>, _>>()?;
    let mut failed = None;
    let result = txn::run(&connection.api, true, &cancelled, |txn| apply(txn, &statements, &mut failed));
    match result {
        Ok(()) => Ok(MutationOutcome::new(changes.len() as u64)),
        Err(TxnError::CommitUnknown(error)) => Err(BackendError::with_code(
            codes::MUTATION_COMMIT_UNKNOWN,
            format!("the changes were sent to be committed and may or may not have been applied: {}", error.message()),
        )),
        Err(TxnError::Stopped(Stop::Api(error))) if error.cancelled() || cancelled() => {
            Err(BackendError::with_code(codes::MUTATION_CANCELLED, "operation cancelled; nothing was changed"))
        }
        Err(TxnError::Stopped(stop)) => {
            let error = match stop {
                Stop::Api(error) => error.into_backend(Area::Mutation),
                Stop::Refused(error) => error,
            };
            Err(match failed {
                Some(index) => at(index, error),
                None => error,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_driver_kit::api::OperationId;

    fn table(dialect: Dialect, columns: &[(&str, &str, bool)], key: &[&str]) -> Table {
        Table {
            name: "t".into(),
            qualified: dialect.qualified("app", "t"),
            columns: columns
                .iter()
                .map(|(name, code, generated)| {
                    let param = json!({ "code": code });
                    ((*name).to_owned(), Target { ty: Ty::parse(&param), param, generated: *generated })
                })
                .collect(),
            key: key.iter().map(|name| (*name).to_owned()).collect(),
        }
    }

    fn change(value: Value) -> SqlRowChange {
        serde_json::from_value(value).unwrap()
    }

    const COLUMNS: [(&str, &str, bool); 5] =
        [("id", "INT64", false), ("part", "STRING", false), ("score", "FLOAT64", false), ("len", "INT64", true), ("doc", "JSON", false)];

    #[test]
    fn a_change_is_a_statement_with_typed_parameters() {
        let google = table(Dialect::Google, &COLUMNS, &["id", "part"]);
        let update = change(json!({"op": "update", "key": {"part": "a", "id": 7, "score": "NaN"}, "values": {"score": "1.5", "doc": null}}));
        assert_eq!(
            statement(Dialect::Google, &google, &update).unwrap(),
            json!({
                "sql": "UPDATE `app`.`t` SET `doc` = @p1, `score` = @p2 WHERE `id` = @p3 AND `part` = @p4 AND IS_NAN(`score`)",
                "params": {"p1": null, "p2": 1.5, "p3": "7", "p4": "a"},
                "paramTypes": {"p1": {"code": "JSON"}, "p2": {"code": "FLOAT64"}, "p3": {"code": "INT64"}, "p4": {"code": "STRING"}},
            })
        );
        let postgres = table(Dialect::Postgres, &COLUMNS, &["id"]);
        let delete = change(json!({"op": "delete", "key": {"id": "7", "part": null}}));
        assert_eq!(
            statement(Dialect::Postgres, &postgres, &delete).unwrap()["sql"],
            "DELETE FROM \"app\".\"t\" WHERE \"id\" = $1 AND \"part\" IS NULL"
        );
        let insert = change(json!({"op": "insert", "values": {"part": "x", "id": 1}}));
        assert_eq!(statement(Dialect::Google, &google, &insert).unwrap()["sql"], "INSERT INTO `app`.`t` (`id`, `part`) VALUES (@p1, @p2)");
    }

    #[test]
    fn a_change_that_cannot_be_made_safely_is_refused() {
        let google = table(Dialect::Google, &COLUMNS, &["id", "part"]);
        let code = |value: Value| statement(Dialect::Google, &google, &change(value)).unwrap_err().code.unwrap().into_owned();
        assert_eq!(code(json!({"op": "delete", "key": {"id": 1}})), "mutation.bad_request", "half a primary key");
        assert_eq!(code(json!({"op": "delete", "key": {}})), "mutation.bad_request");
        assert_eq!(code(json!({"op": "delete", "key": {"id": 1, "part": "a", "doc": "{}"}})), "mutation.bad_request");
        assert_eq!(code(json!({"op": "delete", "key": {"id": 1, "part": "a", "nope": 1}})), "mutation.bad_request");
        assert_eq!(code(json!({"op": "update", "key": {"id": 1, "part": "a"}, "values": {"len": 2}})), "mutation.value_not_editable");
        assert_eq!(code(json!({"op": "insert", "values": {"len": 2}})), "mutation.value_not_editable");
        assert_eq!(code(json!({"op": "insert", "values": {"id": "x"}})), "mutation.invalid_value");
        assert_eq!(code(json!({"op": "insert", "values": {}})), "mutation.unsupported");
        let keyless = table(Dialect::Google, &COLUMNS, &[]);
        let error = statement(Dialect::Google, &keyless, &change(json!({"op": "delete", "key": {"id": 1}}))).unwrap_err();
        assert!(error.message.contains("no primary key column"), "{}", error.message);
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

    #[test]
    fn a_double_given_as_a_number_reaches_the_parameter_unchanged() {
        let google = table(Dialect::Google, &COLUMNS, &["score"]);
        // As a request's text arrives.
        let delete = change(serde_json::from_str(r#"{"op":"delete","key":{"score":907.3038322028689}}"#).unwrap());
        let sent = statement(Dialect::Google, &google, &delete).unwrap();
        assert_eq!(sent["params"]["p1"].as_f64().map(f64::to_bits), Some(907.3038322028689_f64.to_bits()));
    }
}
