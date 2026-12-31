//! Row changes by the declared primary key (`engine_driver_api::sql`), as one job.
//!
//! * BigQuery does not enforce a primary key, so the changes are checked as they run: they are a script in a transaction,
//!   in which an `update` or `delete` that touched no row or more than one (`@@row_count`) rolls all of it back, and so does
//!   an `insert`, or an `update` of a key, whose new key a row already has. A concurrent insert is not seen by that check.
//! * Every statement of a script is a job of its own, which takes a second or so and is billed by what it reads: inserts of
//!   the same columns that follow each other are one statement, and their keys are looked for together.
//! * Values are query parameters of the column's own type; a value the type cannot hold is refused before anything is sent.
//! * `update` and `delete` name every primary key column in `key`; any other key column is compared too (`null` is
//!   `IS NULL`). A table without a primary key takes inserts only, and a generated column is not written. A view, an external
//!   table or a snapshot takes no change.
//! * A batch is one request: all of it or nothing. A write that got no answer, or whose job was stopped by someone else
//!   after it may have committed, is `mutation.commit_unknown`.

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
/// The script's own variable: the rows a change touched, or the insert of a group whose key is taken. No column has this
/// name: a column and a variable must not be taken for each other.
const COUNT: &str = "tablex_rows";
/// What the script raises: the change's number behind it, and for `ROWS` the rows it touched.
const ROWS: &str = "tablex:rows:";
const DUPLICATE: &str = "tablex:duplicate:";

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
    /// Empty: rows are added only.
    key: Vec<String>,
}

/// Whether a row can be added to the `Table` resource, and whether one can be changed or deleted (else why not).
pub(crate) fn rows_allowed(resource: &Value) -> (bool, Result<(), &'static str>) {
    if resource["type"].as_str().is_some_and(|kind| kind != "TABLE") {
        return (false, Err("is not a table of its own (a view, an external table or a snapshot), so its rows cannot be edited"));
    }
    match catalog::primary_key(resource).is_empty() {
        true => (true, Err(NO_KEY)),
        false => (true, Ok(())),
    }
}

/// Said of a table of another project than the connection's.
pub(crate) const READ_ONLY_PROJECT: &str = "is in another project, which this connection only reads: connect to that project to change it";

const NO_KEY: &str = "has no primary key, so an existing row cannot be named: rows can be added, not changed or deleted";

fn unsupported(name: &str, why: &str) -> BackendError {
    BackendError::with_code(codes::MUTATION_UNSUPPORTED, format!("`{name}` {why}: use a statement for that"))
}

impl Table {
    /// From the `Table` resource of a table of its own.
    fn of(qualified: String, name: &str, resource: &Value) -> Result<Self, BackendError> {
        if let (false, Err(why)) = rows_allowed(resource) {
            return Err(unsupported(name, why));
        }
        let columns = catalog::fields(resource)
            .iter()
            .map(|field| {
                let column = field["name"].as_str().unwrap_or_default().to_owned();
                (column, Target { ty: Ty::of(field), generated: field["generatedColumn"].is_object() })
            })
            .collect();
        Ok(Self { name: name.to_owned(), qualified, columns, key: catalog::primary_key(resource) })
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

    /// `a = .. AND b IS NULL ..` for the columns `names` with their values in `key` (absent is null).
    fn condition<'a>(
        &mut self,
        table: &Table,
        names: impl IntoIterator<Item = &'a String>,
        key: &Map<String, Value>,
    ) -> Result<(), BackendError> {
        for (index, name) in names.into_iter().enumerate() {
            if index > 0 {
                self.sql.push_str(" AND ");
            }
            let column = table.column(name)?;
            if matches!(column.ty, Ty::Json | Ty::Geography | Ty::Array(_) | Ty::Struct(_) | Ty::Other(_)) {
                return Err(bad_request(format!("column `{name}` cannot be compared, so it cannot be part of a key")));
            }
            let value = key.get(name).unwrap_or(&Value::Null);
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

    /// ` WHERE ..`: every primary key column, and whatever else the key names.
    fn predicate(&mut self, table: &Table, key: &Map<String, Value>) -> Result<(), BackendError> {
        if table.key.is_empty() {
            return Err(unsupported(&table.name, NO_KEY));
        }
        if let Some(missing) = table.key.iter().find(|column| !key.contains_key(*column)) {
            return Err(bad_request(format!("the key does not name the primary key column `{missing}`")));
        }
        // The primary key first, in its own order, so that one change always makes one statement.
        let mut names: Vec<&String> = key.keys().filter(|name| !table.key.contains(name)).collect();
        names.sort();
        self.sql.push_str(" WHERE ");
        self.condition(table, table.key.iter().chain(names), key)
    }

    /// Before change `index`: stop if a row already has the key `new` (other than the row `old` names).
    fn refuse_duplicate(
        &mut self,
        table: &Table,
        index: usize,
        new: &Map<String, Value>,
        old: Option<&Map<String, Value>>,
    ) -> Result<(), BackendError> {
        self.sql.push_str(&format!("IF EXISTS(SELECT 1 FROM {} WHERE ", table.qualified));
        self.condition(table, &table.key, new)?;
        if let Some(old) = old {
            // `IS NOT TRUE`: a row with a NULL in its key is not the one `old` names.
            self.sql.push_str(" AND (");
            self.condition(table, &table.key, old)?;
            self.sql.push_str(") IS NOT TRUE");
        }
        self.sql.push_str(&format!(") THEN ROLLBACK TRANSACTION; RAISE USING MESSAGE = '{DUPLICATE}{index}';\nEND IF;\n"));
        Ok(())
    }

    /// `changes`, inserts of the same columns (`first` is the number of the first one), as one statement ending in `;`. The
    /// keys of several are looked for before it, by one read of the key columns.
    fn inserts(
        &mut self,
        table: &Table,
        changes: &[SqlRowChange],
        first: usize,
        at: impl Fn(usize, BackendError) -> BackendError,
    ) -> Result<(), BackendError> {
        let mut names: Vec<&String> = changes[0].values.keys().collect();
        if names.is_empty() {
            return Err(at(first, BackendError::with_code(codes::MUTATION_UNSUPPORTED, "an insert needs at least one value")));
        }
        // In name order: the same change gives the same statement.
        names.sort();
        let keyed = changes.len() > 1 && whole_key(table, &changes[0]);
        // The rows, and their numbers with their keys, written aside: both name the same parameters.
        let before = std::mem::take(&mut self.sql);
        let (mut rows, mut keys, mut firsts) = (String::new(), String::new(), String::new());
        for (offset, change) in changes.iter().enumerate() {
            let index = first + offset;
            let mut cells: HashMap<&str, String> = HashMap::new();
            rows.push_str(if offset > 0 { ",\n(" } else { "(" });
            for (column, name) in names.iter().enumerate() {
                self.sql.clear();
                table.writable(name).and_then(|target| self.bind(name, target, &change.values[*name])).map_err(|error| at(index, error))?;
                if column > 0 {
                    rows.push_str(", ");
                }
                rows.push_str(&self.sql);
                if keyed && table.key.contains(*name) {
                    cells.insert(name.as_str(), self.sql.clone());
                }
            }
            rows.push(')');
            if keyed {
                let separator = if offset > 0 { ", " } else { "" };
                keys.push_str(&if offset > 0 { format!("{separator}({index}") } else { format!("STRUCT({index} AS n") });
                for (part, name) in table.key.iter().enumerate() {
                    keys.push_str(", ");
                    keys.push_str(&cells[name.as_str()]);
                    if offset == 0 {
                        keys.push_str(&format!(" AS k{part}"));
                    }
                }
                keys.push(')');
                firsts.push_str(separator);
                firsts.push_str(&cells[table.key[0].as_str()]);
            }
        }
        self.sql = before;
        if keyed {
            let ident = |name: &String| {
                let mut ident = String::new();
                push_ident(&mut ident, name);
                ident
            };
            let same: Vec<String> = table.key.iter().enumerate().map(|(part, name)| format!("stored.{} = added.k{part}", ident(name))).collect();
            let parts: Vec<String> = (0..table.key.len()).map(|part| format!("k{part}")).collect();
            // The list of the first key column lets BigQuery leave out the partitions and blocks that hold none of them.
            self.sql.push_str(&format!(
                "SET {COUNT} = (WITH added AS (SELECT * FROM UNNEST([{keys}]))\n\
                 SELECT MIN(n) FROM (\n\
                 SELECT added.n FROM {} AS stored JOIN added ON {} WHERE stored.{} IN ({firsts})\n\
                 UNION ALL SELECT MAX(n) FROM added GROUP BY {} HAVING COUNT(*) > 1));\n\
                 IF {COUNT} IS NOT NULL THEN ROLLBACK TRANSACTION; RAISE USING MESSAGE = CONCAT('{DUPLICATE}', CAST({COUNT} AS STRING));\nEND IF;\n",
                table.qualified,
                same.join(" AND "),
                ident(&table.key[0]),
                parts.join(", "),
            ));
        }
        self.sql.push_str(&format!("INSERT INTO {} (", table.qualified));
        for (index, name) in names.iter().enumerate() {
            if index > 0 {
                self.sql.push_str(", ");
            }
            push_ident(&mut self.sql, name);
        }
        self.sql.push_str(") VALUES ");
        self.sql.push_str(&rows);
        self.sql.push(';');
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
            SqlRowOp::Insert => return self.inserts(table, std::slice::from_ref(change), 0, |_, error| error),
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

/// The primary key a change gives its row, when it sets any of its columns to a value.
fn new_key(table: &Table, change: &SqlRowChange) -> Option<Map<String, Value>> {
    if change.op == SqlRowOp::Delete || !table.key.iter().any(|column| change.values.contains_key(column)) {
        return None;
    }
    let key: Map<String, Value> = table
        .key
        .iter()
        .map(|column| {
            // An update keeps the columns of the key it does not set.
            let value = change.values.get(column).or_else(|| change.key.get(column));
            (column.clone(), value.cloned().unwrap_or(Value::Null))
        })
        .collect();
    key.values().any(|value| !value.is_null()).then_some(key)
}

/// Whether an insert gives its row a value for every column of the primary key.
fn whole_key(table: &Table, change: &SqlRowChange) -> bool {
    !table.key.is_empty() && table.key.iter().all(|column| change.values.get(column).is_some_and(|value| !value.is_null()))
}

/// How many of `changes`, from the first, are inserts that one statement makes: of the same columns, and all with their
/// whole key or all with none of it (a key that is partly `NULL` is looked for by itself).
fn alike(table: &Table, changes: &[SqlRowChange]) -> usize {
    let first = &changes[0];
    let kind = |change: &SqlRowChange| (whole_key(table, change), new_key(table, change).is_some());
    let of = kind(first);
    if first.op != SqlRowOp::Insert || of == (false, true) {
        return 1;
    }
    let same = |change: &&SqlRowChange| {
        change.op == SqlRowOp::Insert
            && change.values.len() == first.values.len()
            && change.values.keys().all(|name| first.values.contains_key(name))
            && kind(change) == of
    };
    1 + changes[1..].iter().take_while(same).count()
}

/// The script that makes `changes`, all or nothing. One statement that looks for no key is atomic as it is.
pub(crate) fn script(table: &Table, changes: &[SqlRowChange], batch: bool) -> Result<Script, BackendError> {
    let mut groups = Vec::new();
    let mut from = 0;
    while from < changes.len() {
        let count = alike(table, &changes[from..]);
        groups.push(from..from + count);
        from += count;
    }
    let counted = groups.iter().any(|group| changes[group.start].op != SqlRowOp::Insert || (group.len() > 1 && whole_key(table, &changes[group.start])));
    let transaction = groups.len() > 1 || counted || changes.iter().any(|change| new_key(table, change).is_some());
    let mut script = Script::default();
    if counted {
        script.sql.push_str(&format!("DECLARE {COUNT} INT64;\n"));
    }
    if transaction {
        script.sql.push_str("BEGIN TRANSACTION;\n");
    }
    let at = |index: usize, mut error: BackendError| {
        if batch {
            error.message = format!("change {index}: {}", error.message);
        }
        error
    };
    for group in groups {
        let (index, change) = (group.start, &changes[group.start]);
        if group.len() > 1 {
            script.inserts(table, &changes[group], index, at)?;
        } else {
            if let Some(new) = new_key(table, change) {
                let old = (change.op == SqlRowOp::Update).then_some(&change.key);
                script.refuse_duplicate(table, index, &new, old).map_err(|error| at(index, error))?;
            }
            script.statement(table, change).map_err(|error| at(index, error))?;
        }
        if change.op != SqlRowOp::Insert {
            // Only one row is the good case: none, several, or no count at all undo everything.
            script.sql.push_str(&format!(
                "\nSET {COUNT} = @@row_count;\n\
                 IF {COUNT} IS NULL OR {COUNT} != 1 THEN ROLLBACK TRANSACTION; RAISE USING MESSAGE = CONCAT('{ROWS}{index}:', IFNULL(CAST({COUNT} AS STRING), '?'));\n\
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
    // The text behind `marker`, and the words that name the change.
    let raised = |marker: &str| {
        let after = &error.message[error.message.find(marker)? + marker.len()..];
        let index: String = after.chars().take_while(char::is_ascii_digit).collect();
        let at = if batch { format!("change {index}: ") } else { String::new() };
        Some((at, &after[index.len()..]))
    };
    if let Some((at, rows)) = raised(ROWS) {
        let rows: String = rows.trim_start_matches(':').chars().take_while(char::is_ascii_digit).collect();
        return match rows.parse::<u64>() {
            Ok(0) => BackendError::with_code(
                codes::MUTATION_NO_ROWS_AFFECTED,
                format!("{at}no row has this key any more: reload the table. Nothing was changed"),
            ),
            Ok(rows) => BackendError::with_code(
                codes::MUTATION_IDENTITY_NOT_UNIQUE,
                format!("{at}the key matches {rows} rows (BigQuery does not enforce a primary key). Nothing was changed"),
            ),
            Err(_) => Area::Mutation.error("failed", format!("{at}the server did not say how many rows changed. Nothing was changed")),
        };
    }
    if let Some((at, _)) = raised(DUPLICATE) {
        return Area::Mutation.error(
            "failed",
            format!("{at}a row with this primary key already exists (BigQuery does not enforce the key, so tablex checks it). Nothing was changed"),
        );
    }
    let failed = Area::Mutation.error("failed", format!("{}; nothing was changed", error.sentence()));
    // Another transaction was changing the table.
    match error.message.contains("concurrent update") {
        true => failed.retryable(),
        false => failed,
    }
}

/// What a job stopped by someone else left behind: it may have committed, unless its statements' jobs say otherwise.
/// `Ok` when the `COMMIT` ran.
fn stopped(connection: &Connection, done: &Value) -> Result<(), BackendError> {
    let message = job_error(&done["status"]["errorResult"]).message;
    let nothing = || Area::Mutation.error("interrupted", format!("the job was stopped; nothing was changed: {message}")).retryable();
    if done["statistics"]["startTime"].is_null() {
        return Err(nothing());
    }
    // A listing that fails proves nothing.
    let children = catalog::bounded(connection, |cancelled| job::children(&connection.api, done, cancelled)).unwrap_or_default();
    let failed = |child: &Value| !child["status"]["errorResult"].is_null() || !child["errorResult"].is_null();
    let ran = |child: &Value, kind: &str| child["statistics"]["query"]["statementType"] == kind && !failed(child);
    if children.iter().any(|child| ran(child, "COMMIT_TRANSACTION")) {
        return Ok(());
    }
    // A script ends at the statement that failed, so no `COMMIT` came after it.
    if children.iter().any(|child| failed(child) || ran(child, "ROLLBACK_TRANSACTION")) {
        return Err(nothing());
    }
    Err(BackendError::with_code(
        codes::MUTATION_COMMIT_UNKNOWN,
        format!("the job was stopped after it started and may or may not have committed the changes: {message}"),
    ))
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
    if connection.elsewhere(connection.project(request.database.as_deref()).map_err(bad_request)?) {
        return Err(BackendError::with_code(codes::MUTATION_UNSUPPORTED, format!("`{name}` {READ_ONLY_PROJECT}")));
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
        .read(&catalog::table_path(connection, project, &dataset, name), catalog::TIMEOUT, &cancelled)
        .map_err(|error| match error.cancelled() {
            true => nothing_sent(),
            false => error.into_backend(Area::Mutation),
        })?;
    let table = Table::of(qualified(&[project, &dataset, name]), name, &resource)?;
    let batch = request.kind == "batch";
    // Every change is checked before anything is sent.
    let script = script(&table, &changes, batch)?;
    let mut query = query_fields(connection, &script.sql, &(project.clone(), None));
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
    connection.forget_results();
    let location = resource["location"].as_str().map(str::to_owned);
    let done = job::write(&connection.api, query, location, &cancelled).map_err(|error| match error {
        WriteError::NotRun(error) if error.cancelled() => nothing_sent(),
        WriteError::NotRun(error) => error.into_backend(Area::Mutation),
        WriteError::Unknown { job, reason } => BackendError::with_code(
            codes::MUTATION_COMMIT_UNKNOWN,
            format!("the changes were sent and may or may not have been applied (job {job}): {reason}"),
        ),
    })?;
    let error = &done["status"]["errorResult"];
    if error["reason"] == "stopped" {
        stopped(connection, &done)?;
    } else if !error.is_null() {
        return Err(failure(error, batch));
    }
    Ok(MutationOutcome::new(changes.len() as u64))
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
    fn changes_are_a_transaction_that_checks_every_row() {
        let table = table(&COLUMNS, &["id", "part"]);
        let changes = changes_of(json!([
            {"op": "update", "key": {"part": "a", "id": 7, "score": "NaN"}, "values": {"score": "1.5", "doc": "{\"a\":1}"}},
            {"op": "insert", "values": {"part": "x", "id": 1, "score": null}},
            {"op": "delete", "key": {"id": "8", "part": null}},
        ]));
        let built = script(&table, &changes, true).unwrap();
        let check = |index: u8| {
            format!(
                "SET tablex_rows = @@row_count;\n\
                 IF tablex_rows IS NULL OR tablex_rows != 1 THEN ROLLBACK TRANSACTION; RAISE USING MESSAGE = CONCAT('tablex:rows:{index}:', IFNULL(CAST(tablex_rows AS STRING), '?'));\n\
                 END IF;\n"
            )
        };
        assert_eq!(
            built.sql,
            format!(
                "DECLARE tablex_rows INT64;\nBEGIN TRANSACTION;\n\
                 UPDATE `p`.`d`.`t` SET `doc` = PARSE_JSON(@p1), `score` = @p2 WHERE `id` = @p3 AND `part` = @p4 AND IS_NAN(`score`);\n{}\
                 IF EXISTS(SELECT 1 FROM `p`.`d`.`t` WHERE `id` = @p5 AND `part` = @p6) THEN ROLLBACK TRANSACTION; RAISE USING MESSAGE = 'tablex:duplicate:1';\nEND IF;\n\
                 INSERT INTO `p`.`d`.`t` (`id`, `part`, `score`) VALUES (@p7, @p8, NULL);\n\
                 DELETE FROM `p`.`d`.`t` WHERE `id` = @p9 AND `part` IS NULL;\n{}COMMIT TRANSACTION;",
                check(0),
                check(2)
            )
        );
        assert_eq!(
            built.params[2],
            json!({"name": "p3", "parameterType": {"type": "INT64"}, "parameterValue": {"value": "7"}})
        );
        assert_eq!(built.params[0]["parameterType"]["type"], "STRING");
        assert_eq!(built.params.len(), 9);
    }

    #[test]
    fn a_new_key_is_looked_for_before_it_is_written() {
        let table = table(&COLUMNS, &["id", "part"]);
        let text = |change: Value| script(&table, &changes_of(json!([change])), false).unwrap().sql;
        // Atomic without a transaction: nothing of the key is set, so there is nothing to look for.
        assert_eq!(text(json!({"op": "insert", "values": {"score": 1}})), "INSERT INTO `p`.`d`.`t` (`score`) VALUES (@p1);\n");
        assert_eq!(text(json!({"op": "insert", "values": {"id": null, "score": 1}})), "INSERT INTO `p`.`d`.`t` (`id`, `score`) VALUES (NULL, @p1);\n");
        let insert = text(json!({"op": "insert", "values": {"id": 1}}));
        assert!(insert.starts_with("BEGIN TRANSACTION;\nIF EXISTS(SELECT 1 FROM `p`.`d`.`t` WHERE `id` = @p1 AND `part` IS NULL) THEN ROLLBACK"), "{insert}");
        assert!(!insert.contains("DECLARE") && insert.ends_with("COMMIT TRANSACTION;"), "{insert}");
        // An update of a key looks for the new one, its own row left out.
        let update = text(json!({"op": "update", "key": {"id": 1, "part": "a"}, "values": {"id": 2}}));
        assert!(
            update.contains("IF EXISTS(SELECT 1 FROM `p`.`d`.`t` WHERE `id` = @p1 AND `part` = @p2 AND (`id` = @p3 AND `part` = @p4) IS NOT TRUE)"),
            "{update}"
        );
        assert!(!text(json!({"op": "update", "key": {"id": 1, "part": "a"}, "values": {"score": 2}})).contains("EXISTS"));
    }

    #[test]
    fn inserts_that_follow_each_other_are_one_statement_and_one_look_for_their_keys() {
        let keyed = table(&COLUMNS, &["id", "part"]);
        let built = script(&keyed, &changes_of(json!([
            {"op": "insert", "values": {"id": 1, "part": "a", "score": 1}},
            {"op": "insert", "values": {"part": "b", "id": 2, "score": null}},
        ])), true).unwrap();
        assert_eq!(
            built.sql,
            "DECLARE tablex_rows INT64;\nBEGIN TRANSACTION;\n\
             SET tablex_rows = (WITH added AS (SELECT * FROM UNNEST([STRUCT(0 AS n, @p1 AS k0, @p2 AS k1), (1, @p4, @p5)]))\n\
             SELECT MIN(n) FROM (\n\
             SELECT added.n FROM `p`.`d`.`t` AS stored JOIN added ON stored.`id` = added.k0 AND stored.`part` = added.k1 WHERE stored.`id` IN (@p1, @p4)\n\
             UNION ALL SELECT MAX(n) FROM added GROUP BY k0, k1 HAVING COUNT(*) > 1));\n\
             IF tablex_rows IS NOT NULL THEN ROLLBACK TRANSACTION; RAISE USING MESSAGE = CONCAT('tablex:duplicate:', CAST(tablex_rows AS STRING));\nEND IF;\n\
             INSERT INTO `p`.`d`.`t` (`id`, `part`, `score`) VALUES (@p1, @p2, @p3),\n(@p4, @p5, NULL);\n\
             COMMIT TRANSACTION;"
        );
        assert_eq!(built.params.len(), 5);

        // Without a key: one statement, atomic as it is.
        let rows: Vec<Value> = (0..500).map(|id| json!({"op": "insert", "values": {"id": id}})).collect();
        let built = script(&table(&COLUMNS, &[]), &changes_of(Value::Array(rows)), true).unwrap();
        assert!(built.sql.starts_with("INSERT INTO") && built.sql.matches("INSERT").count() == 1 && !built.sql.contains("TRANSACTION"));
        assert_eq!(built.params.len(), 500);

        // Other columns, a key that is partly NULL and another kind of change end a group; the numbers go on.
        let built = script(&keyed, &changes_of(json!([
            {"op": "insert", "values": {"id": 1, "part": "a"}},
            {"op": "insert", "values": {"id": 2, "part": null}},
            {"op": "insert", "values": {"id": 3, "part": null}},
            {"op": "insert", "values": {"id": 4, "part": "b"}},
            {"op": "insert", "values": {"id": 5, "part": "c"}},
            {"op": "insert", "values": {"id": 6, "part": "d", "score": 1}},
            {"op": "delete", "key": {"id": 7, "part": "e"}},
        ])), true).unwrap();
        assert_eq!(built.sql.matches("INSERT INTO").count(), 5, "{}", built.sql);
        assert!(built.sql.contains("STRUCT(3 AS n,") && built.sql.contains("tablex:duplicate:5'") && built.sql.contains("tablex:rows:6:"), "{}", built.sql);

        // The row a value is refused in is named.
        let error = script(&keyed, &changes_of(json!([
            {"op": "insert", "values": {"id": 1, "part": "a"}},
            {"op": "insert", "values": {"id": "x", "part": "b"}},
        ])), true).err().expect("refused");
        assert!(error.message.starts_with("change 1: column `id`"), "{}", error.message);
    }

    #[test]
    fn a_table_without_a_key_takes_inserts_only() {
        let keyless = table(&COLUMNS, &[]);
        let insert = changes_of(json!([{"op": "insert", "values": {"id": 1}}]));
        assert_eq!(script(&keyless, &insert, false).unwrap().sql, "INSERT INTO `p`.`d`.`t` (`id`) VALUES (@p1);\n");
        for change in [json!({"op": "delete", "key": {"id": 1}}), json!({"op": "update", "key": {"id": 1}, "values": {"part": "a"}})] {
            let error = script(&keyless, &changes_of(json!([change])), false).err().expect("refused");
            assert_eq!(error.code.as_deref(), Some("mutation.unsupported"));
            assert!(error.message.contains("no primary key") && error.message.contains("added"), "{}", error.message);
        }
        assert_eq!(rows_allowed(&json!({"type": "TABLE"})), (true, Err(NO_KEY)));
        assert!(matches!(rows_allowed(&json!({"type": "VIEW"})), (false, Err(_))));
        assert_eq!(rows_allowed(&json!({"type": "TABLE", "tableConstraints": {"primaryKey": {"columns": ["id"]}}})), (true, Ok(())));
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
        assert_eq!(refused(json!({"type": "VIEW", "tableConstraints": {"primaryKey": {"columns": ["id"]}}})), "mutation.unsupported");
        let generated = Table::of("`t`".into(), "t", &json!({"type": "TABLE",
            "schema": {"fields": [{"name": "id", "type": "INTEGER", "generatedColumn": {}}]},
            "tableConstraints": {"primaryKey": {"columns": ["id"]}}}))
        .unwrap();
        let error = script(&generated, &changes_of(json!([{"op": "insert", "values": {"id": 1}}])), false).err().unwrap();
        assert_eq!(error.code.as_deref(), Some("mutation.value_not_editable"));
    }

    /// The emulator's `tables.get` keeps no primary key, so no update or delete reaches it through the driver: the script
    /// itself is sent to it here. It ignores the `IF`s, so the checks are not tried there, and it keeps a script's variables
    /// for the jobs after it.
    #[test]
    #[ignore = "needs TABLEX_BIGQUERY_ENDPOINT (the emulator)"]
    fn the_emulator_takes_the_script_of_inserts() {
        let endpoint = std::env::var("TABLEX_BIGQUERY_ENDPOINT").expect("set TABLEX_BIGQUERY_ENDPOINT");
        let kit = crate::testing::Kit::connect(&format!("bigquery://tablex-test/demo?endpoint={endpoint}")).expect("connect");
        let name = format!("tx_script_{}", std::process::id() % 100_000);
        kit.query(&format!("CREATE TABLE demo.{name} (id INT64 NOT NULL, part STRING, score FLOAT64, doc JSON)")).expect("table");
        let fields: Vec<Value> = COLUMNS.iter().map(|(name, kind)| json!({ "name": name, "type": kind })).collect();
        let resource = json!({"type": "TABLE", "schema": {"fields": fields}, "tableConstraints": {"primaryKey": {"columns": ["id"]}}});
        let table = Table::of(qualified(&["tablex-test", "demo", &name]), &name, &resource).unwrap();
        let api = std::sync::Arc::new(crate::api::Api::new(&endpoint, "tablex-test".into(), None, None));
        let send = |changes: Value| {
            let built = script(&table, &changes_of(changes), true).unwrap();
            let query = json!({"query": built.sql, "useLegacySql": false, "parameterMode": "NAMED", "queryParameters": built.params});
            job::write(&api, query, None, &|| false).unwrap_or_else(|error| panic!("{error:?}"))
        };
        let done = send(json!([{"op": "insert", "values": {"id": 1, "part": "a", "score": "1.5", "doc": "{\"a\":1}"}}]));
        assert_eq!(done["status"]["errorResult"], Value::Null, "{done}");
        let two = send(json!([
            {"op": "insert", "values": {"id": 2, "part": "b", "score": null, "doc": "[]"}},
            {"op": "insert", "values": {"id": 3, "part": "c", "score": "3", "doc": null}},
        ]));
        assert_eq!(two["status"]["errorResult"], Value::Null, "{two}");
        // The look for taken keys, which the emulator works out but whose `IF` it ignores: asked by itself.
        let taken = |changes: Value| {
            let built = script(&table, &changes_of(changes), true).unwrap();
            let look = built.sql.split_once("SET tablex_rows = (").and_then(|(_, rest)| rest.split_once(");\nIF ")).expect("a look").0;
            let used: Vec<&Value> = built.params.iter().filter(|param| look.contains(&format!("@{}", param["name"].as_str().unwrap()))).collect();
            let query = json!({"query": look, "useLegacySql": false, "parameterMode": "NAMED", "queryParameters": used});
            let answer = api.send("POST", "queries", Some(&query), std::time::Duration::from_secs(20), &|| false).unwrap_or_else(|error| panic!("{error:?}"));
            answer["rows"][0]["f"][0]["v"].as_str().map(str::to_owned)
        };
        let insert = |id: i64| json!({"op": "insert", "values": {"id": id, "part": "z"}});
        assert_eq!(taken(json!([insert(8), insert(9)])), None);
        assert_eq!(taken(json!([insert(8), insert(3), insert(9)])).as_deref(), Some("1"), "a row has it");
        assert_eq!(taken(json!([insert(8), insert(9), insert(8)])).as_deref(), Some("2"), "two of the new rows have it");
        let counted = send(json!([{"op": "update", "key": {"id": 1}, "values": {"score": "2.5"}}]));
        eprintln!("the emulator says of a counted change: {}", counted["status"]["errorResult"]);
        let grid = kit.query(&format!("SELECT id, score FROM demo.{name} ORDER BY id")).expect("read");
        eprintln!("and keeps: {:?}", grid.rows);
        assert_eq!(grid.rows.len(), 3);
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
