//! The `CREATE` statement of a table, a view or a routine, written from its resource (`tables.get`, `routines.get`): no
//! query is run for it, since BigQuery bills queries. What the resource holds and this does not write is named in a comment
//! line; row access policies and grants are not in the resource at all.

use crate::dialect::qualified;
use crate::types::Ty;
use chrono::{DateTime, SecondsFormat};
use serde_json::Value;

/// A GoogleSQL string literal.
pub(crate) fn literal(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn identifier(name: &str) -> String {
    qualified(&[name])
}

fn text(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.is_empty())
}

fn items(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

/// Milliseconds since 1970, as the API writes a time, as a `TIMESTAMP` literal.
fn moment(millis: &Value) -> Option<String> {
    let instant = DateTime::from_timestamp_millis(millis.as_str()?.parse().ok()?)?;
    Some(format!("TIMESTAMP {}", literal(&instant.to_rfc3339_opts(SecondsFormat::AutoSi, true))))
}

/// A `{projectId, datasetId, tableId}`.
fn reference(table: &Value) -> String {
    let part = |name: &str| table[name].as_str().unwrap_or_default();
    qualified(&[part("projectId"), part("datasetId"), part("tableId")])
}

/// ` OPTIONS(a=.., b=..)`, or nothing.
fn options(list: Vec<(&str, String)>, separator: &str) -> String {
    if list.is_empty() {
        return String::new();
    }
    let list: Vec<String> = list.into_iter().map(|(name, value)| format!("{name}={value}")).collect();
    format!("OPTIONS({})", list.join(separator))
}

fn strings(values: &Value) -> String {
    let list: Vec<String> = items(values).filter_map(Value::as_str).map(literal).collect();
    format!("[{}]", list.join(", "))
}

/// The type of a column or a field as `CREATE TABLE` writes it, a `REPEATED` one as its `ARRAY`.
fn column_type(field: &Value) -> String {
    let mut element = match field["type"].as_str() {
        Some("RECORD" | "STRUCT") => {
            let fields: Vec<String> = items(&field["fields"]).map(column).collect();
            format!("STRUCT<{}>", fields.join(", "))
        }
        _ => {
            let mut plain = field.clone();
            if let Some(object) = plain.as_object_mut() {
                object.remove("mode");
            }
            Ty::of(&plain).name()
        }
    };
    if let Some(length) = text(&field["maxLength"]).filter(|length| *length != "0") {
        element.push_str(&format!("({length})"));
    }
    if let Some(precision) = text(&field["precision"]).filter(|precision| *precision != "0") {
        match text(&field["scale"]) {
            Some(scale) => element.push_str(&format!("({precision}, {scale})")),
            None => element.push_str(&format!("({precision})")),
        }
    }
    if let Some(collation) = text(&field["collation"]) {
        element.push_str(&format!(" COLLATE {}", literal(collation)));
    }
    match field["mode"].as_str() {
        Some("REPEATED") => format!("ARRAY<{element}>"),
        _ => element,
    }
}

/// `` `name` TYPE [DEFAULT ..] [NOT NULL] [OPTIONS(..)] ``.
fn column(field: &Value) -> String {
    let mut out = format!("{} {}", identifier(field["name"].as_str().unwrap_or_default()), column_type(field));
    if let Some(expression) = text(&field["defaultValueExpression"]) {
        out.push_str(&format!(" DEFAULT {expression}"));
    }
    let generated = &field["generatedColumn"];
    if let Some(expression) = text(&generated["generatedExpressionInfo"]["generationExpression"]) {
        out.push_str(&format!(" GENERATED ALWAYS AS ({expression})"));
        if generated["generatedExpressionInfo"]["stored"] == true {
            out.push_str(" STORED");
        }
    }
    if field["mode"] == "REQUIRED" {
        out.push_str(" NOT NULL");
    }
    let mut list = Vec::new();
    if let Some(description) = text(&field["description"]) {
        list.push(("description", literal(description)));
    }
    if let Some(mode) = text(&field["roundingMode"]) {
        list.push(("rounding_mode", literal(mode)));
    }
    if !list.is_empty() {
        out.push(' ');
        out.push_str(&options(list, ", "));
    }
    out
}

/// What a column has that [`column`] does not write.
fn unwritten_of(field: &Value, path: &str, comments: &mut Vec<String>) {
    let name = format!("{path}{}", field["name"].as_str().unwrap_or_default());
    for (key, what) in [("policyTags", "policy tags"), ("dataPolicies", "data policies"), ("dataPolicyList", "data policies"), ("dataGovernanceTagsInfo", "data governance tags")] {
        if field.get(key).is_some_and(|value| !value.is_null()) {
            comments.push(format!("column {name} has {what}, which this statement does not set"));
        }
    }
    let generated = &field["generatedColumn"];
    if generated.is_object() && text(&generated["generatedExpressionInfo"]["generationExpression"]).is_none() {
        comments.push(format!("column {name} is generated in a way the metadata does not spell out"));
    }
    for nested in items(&field["fields"]) {
        unwritten_of(nested, &format!("{name}."), comments);
    }
}

/// `PARTITION BY ..` as a `CREATE TABLE` writes it; its column, when it has one.
pub(crate) fn partitioning(table: &Value) -> Option<(Option<String>, String)> {
    let type_of = |column: &str| {
        let field = items(&table["schema"]["fields"]).find(|field| field["name"] == column);
        field.and_then(|field| field["type"].as_str()).unwrap_or_default()
    };
    if let Some(time) = table.get("timePartitioning").filter(|time| time.is_object()) {
        let unit = time["type"].as_str().unwrap_or("DAY");
        let column = text(&time["field"]).map(str::to_owned);
        let expression = match column.as_deref() {
            // Partitioned by the time rows arrived.
            None if unit == "DAY" => "_PARTITIONDATE".to_owned(),
            None => format!("TIMESTAMP_TRUNC(_PARTITIONTIME, {unit})"),
            Some(column) => match (type_of(column), unit, identifier(column)) {
                ("DATE", "DAY", name) => name,
                ("DATE", _, name) => format!("DATE_TRUNC({name}, {unit})"),
                ("DATETIME", _, name) => format!("DATETIME_TRUNC({name}, {unit})"),
                (_, _, name) => format!("TIMESTAMP_TRUNC({name}, {unit})"),
            },
        };
        return Some((column, format!("PARTITION BY {expression}")));
    }
    let range = table.get("rangePartitioning").filter(|range| range.is_object())?;
    let column = text(&range["field"])?.to_owned();
    let bound = |name: &str| range["range"][name].as_str().unwrap_or_default();
    let definition = format!(
        "PARTITION BY RANGE_BUCKET({}, GENERATE_ARRAY({}, {}, {}))",
        identifier(&column),
        bound("start"),
        bound("end"),
        bound("interval")
    );
    Some((Some(column), definition))
}

pub(crate) fn clustering(table: &Value) -> Option<(Vec<String>, String)> {
    let columns: Vec<String> = items(&table["clustering"]["fields"]).filter_map(Value::as_str).map(str::to_owned).collect();
    let quoted: Vec<String> = columns.iter().map(|column| identifier(column)).collect();
    let definition = format!("CLUSTER BY {}", quoted.join(", "));
    (!columns.is_empty()).then_some((columns, definition))
}

/// Whether a statement may give a constraint this name: BigQuery makes names such as `fk$1` itself and refuses them from others.
fn may_be_given(name: &str) -> bool {
    !name.starts_with(|first: char| first.is_ascii_digit()) && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The declared keys, neither of which BigQuery enforces.
fn constraints(table: &Value) -> Vec<String> {
    let declared = &table["tableConstraints"];
    let names = |values: Vec<&str>| values.into_iter().map(identifier).collect::<Vec<_>>().join(", ");
    let mut out = Vec::new();
    let key: Vec<&str> = items(&declared["primaryKey"]["columns"]).filter_map(Value::as_str).collect();
    if !key.is_empty() {
        out.push(format!("PRIMARY KEY ({}) NOT ENFORCED", names(key)));
    }
    for foreign in items(&declared["foreignKeys"]) {
        let side = |name: &str| names(items(&foreign["columnReferences"]).filter_map(|pair| pair[name].as_str()).collect());
        let constraint = text(&foreign["name"]).filter(|name| may_be_given(name)).map(|name| format!("CONSTRAINT {} ", identifier(name))).unwrap_or_default();
        out.push(format!(
            "{constraint}FOREIGN KEY ({}) REFERENCES {} ({}) NOT ENFORCED",
            side("referencingColumn"),
            reference(&foreign["referencedTable"]),
            side("referencedColumn")
        ));
    }
    out
}

/// The options a table, a view or a materialized view share.
fn common(table: &Value) -> Vec<(&'static str, String)> {
    let mut list = Vec::new();
    if let Some(description) = text(&table["description"]) {
        list.push(("description", literal(description)));
    }
    if let Some(name) = text(&table["friendlyName"]) {
        list.push(("friendly_name", literal(name)));
    }
    if let Some(labels) = table["labels"].as_object().filter(|labels| !labels.is_empty()) {
        let labels: Vec<String> =
            labels.iter().map(|(key, value)| format!("({}, {})", literal(key), literal(value.as_str().unwrap_or_default()))).collect();
        list.push(("labels", format!("[{}]", labels.join(", "))));
    }
    if let Some(expiry) = moment(&table["expirationTime"]) {
        list.push(("expiration_timestamp", expiry));
    }
    list
}

fn interval(value: &str) -> String {
    format!("INTERVAL {} YEAR TO SECOND", literal(value))
}

fn table_options(table: &Value) -> Vec<(&'static str, String)> {
    let mut list = common(table);
    if let Some(millis) = text(&table["timePartitioning"]["expirationMs"]).and_then(|millis| millis.parse::<f64>().ok()) {
        list.push(("partition_expiration_days", format!("{}", millis / 86_400_000.0)));
    }
    if table["requirePartitionFilter"] == true {
        list.push(("require_partition_filter", "true".into()));
    }
    if let Some(key) = text(&table["encryptionConfiguration"]["kmsKeyName"]) {
        list.push(("kms_key_name", literal(key)));
    }
    if let Some(mode) = text(&table["defaultRoundingMode"]) {
        list.push(("default_rounding_mode", literal(mode)));
    }
    if let Some(staleness) = text(&table["maxStaleness"]) {
        list.push(("max_staleness", interval(staleness)));
    }
    list
}

/// `projects/P/locations/L/connections/C` as the DDL names it.
fn connection_name(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').collect();
    match parts.as_slice() {
        ["projects", project, "locations", location, "connections", name] => identifier(&format!("{project}.{location}.{name}")),
        _ => identifier(path),
    }
}

fn external_options(table: &Value, comments: &mut Vec<String>) -> Vec<(&'static str, String)> {
    let external = &table["externalDataConfiguration"];
    let mut list = table_options(table);
    if let Some(format) = text(&external["sourceFormat"]) {
        list.push(("format", literal(format)));
    }
    list.push(("uris", strings(&external["sourceUris"])));
    let csv = &external["csvOptions"];
    let sheets = &external["googleSheetsOptions"];
    for (name, value) in [("field_delimiter", &csv["fieldDelimiter"]), ("quote", &csv["quote"]), ("encoding", &csv["encoding"]),
        ("null_marker", &csv["nullMarker"]), ("sheet_range", &sheets["range"]), ("compression", &external["compression"])]
    {
        if let Some(value) = value.as_str() {
            list.push((name, literal(value)));
        }
    }
    for (name, value) in [("skip_leading_rows", &csv["skipLeadingRows"]), ("skip_leading_rows", &sheets["skipLeadingRows"])] {
        if let Some(value) = text(value) {
            list.push((name, value.to_owned()));
        }
    }
    if let Some(bad) = external["maxBadRecords"].as_u64().filter(|bad| *bad > 0) {
        list.push(("max_bad_records", bad.to_string()));
    }
    for (name, value) in [
        ("allow_jagged_rows", &csv["allowJaggedRows"]),
        ("allow_quoted_newlines", &csv["allowQuotedNewlines"]),
        ("ignore_unknown_values", &external["ignoreUnknownValues"]),
        ("require_hive_partition_filter", &external["hivePartitioningOptions"]["requirePartitionFilter"]),
    ] {
        if value == true {
            list.push((name, "true".into()));
        }
    }
    if let Some(prefix) = text(&external["hivePartitioningOptions"]["sourceUriPrefix"]) {
        list.push(("hive_partition_uri_prefix", literal(prefix)));
    }
    let written = [
        "sourceFormat", "sourceUris", "csvOptions", "googleSheetsOptions", "compression", "maxBadRecords", "ignoreUnknownValues",
        "hivePartitioningOptions", "connectionId", "schema", "autodetect",
    ];
    for key in external.as_object().into_iter().flat_map(|object| object.keys()) {
        if !written.contains(&key.as_str()) {
            comments.push(format!("the external data configuration also has `{key}`, which is not written here"));
        }
    }
    list
}

fn comment_lines(comments: &[String]) -> String {
    comments.iter().map(|comment| format!("-- {}\n", comment.replace(['\r', '\n'], " "))).collect()
}

/// The statement that makes the `Table` resource `table`, named `name` (quoted, whole).
pub(crate) fn table(table: &Value, name: &str) -> String {
    let kind = table["type"].as_str().unwrap_or("TABLE");
    let mut comments = Vec::new();
    let fields: Vec<&Value> = items(&table["schema"]["fields"]).collect();
    for field in &fields {
        unwritten_of(field, "", &mut comments);
    }
    for key in ["biglakeConfiguration", "tableReplicationInfo", "externalCatalogTableOptions", "resourceTags"] {
        if table.get(key).is_some_and(|value| !value.is_null()) {
            comments.push(format!("the table has `{key}`, which is not written here"));
        }
    }
    let mut body: Vec<String> = fields.iter().map(|field| column(field)).collect();
    body.extend(constraints(table));
    let body = match body.is_empty() {
        true => String::new(),
        false => format!("\n(\n  {}\n)", body.join(",\n  ")),
    };
    let mut clauses = String::new();
    if let Some(collation) = text(&table["defaultCollation"]) {
        clauses.push_str(&format!("\nDEFAULT COLLATE {}", literal(collation)));
    }
    for clause in [partitioning(table).map(|(_, clause)| clause), clustering(table).map(|(_, clause)| clause)].into_iter().flatten() {
        clauses.push('\n');
        clauses.push_str(&clause);
    }
    let block = |list: Vec<(&str, String)>| match list.is_empty() {
        true => String::new(),
        false => format!("\nOPTIONS(\n  {}\n)", list.into_iter().map(|(name, value)| format!("{name}={value}")).collect::<Vec<_>>().join(",\n  ")),
    };
    let statement = match kind {
        "VIEW" | "MATERIALIZED_VIEW" => {
            let view = if kind == "VIEW" { &table["view"] } else { &table["materializedView"] };
            if view["useLegacySql"] == true {
                comments.push("the query is in BigQuery's legacy SQL".into());
            }
            if items(&view["userDefinedFunctionResources"]).next().is_some() {
                comments.push("the view's user-defined function resources are not written here".into());
            }
            let query = view["query"].as_str().unwrap_or_default();
            if kind == "VIEW" {
                // A column list only when a column has something of its own to say.
                let described = fields.iter().any(|field| text(&field["description"]).is_some());
                let columns: Vec<String> = fields
                    .iter()
                    .map(|field| {
                        let quoted = identifier(field["name"].as_str().unwrap_or_default());
                        match text(&field["description"]) {
                            Some(description) => format!("{quoted} OPTIONS(description={})", literal(description)),
                            None => quoted,
                        }
                    })
                    .collect();
                let columns = if described { format!("\n(\n  {}\n)", columns.join(",\n  ")) } else { String::new() };
                format!("CREATE VIEW {name}{columns}{}\nAS\n{query};", block(common(table)))
            } else {
                let mut list = common(table);
                if let Some(refresh) = view["enableRefresh"].as_bool() {
                    list.push(("enable_refresh", refresh.to_string()));
                }
                if let Some(millis) = text(&view["refreshIntervalMs"]).and_then(|millis| millis.parse::<f64>().ok()) {
                    list.push(("refresh_interval_minutes", format!("{}", millis / 60_000.0)));
                }
                if let Some(staleness) = text(&view["maxStaleness"]).or_else(|| text(&table["maxStaleness"])) {
                    list.push(("max_staleness", interval(staleness)));
                }
                if view["allowNonIncrementalDefinition"] == true {
                    list.push(("allow_non_incremental_definition", "true".into()));
                }
                format!("CREATE MATERIALIZED VIEW {name}{clauses}{}\nAS\n{query};", block(list))
            }
        }
        "EXTERNAL" => {
            let external = &table["externalDataConfiguration"];
            let through = text(&external["connectionId"]).map(|id| format!("\nWITH CONNECTION {}", connection_name(id))).unwrap_or_default();
            if external["hivePartitioningOptions"].is_object() {
                comments.push("the partition columns of the files' paths are read from the paths".into());
            }
            let list = external_options(table, &mut comments);
            format!("CREATE EXTERNAL TABLE {name}{body}{through}{};", block(list))
        }
        "SNAPSHOT" => {
            let snapshot = &table["snapshotDefinition"];
            let at = text(&snapshot["snapshotTime"]).map(|time| format!("\nFOR SYSTEM_TIME AS OF TIMESTAMP {}", literal(time))).unwrap_or_default();
            format!("CREATE SNAPSHOT TABLE {name}\nCLONE {}{at}{};", reference(&snapshot["baseTableReference"]), block(common(table)))
        }
        _ => {
            if let Some(clone) = table.get("cloneDefinition").filter(|clone| clone.is_object()) {
                comments.push(format!(
                    "a clone of {}; the statement makes an ordinary table",
                    reference(&clone["baseTableReference"])
                ));
            }
            format!("CREATE TABLE {name}{body}{clauses}{};", block(table_options(table)))
        }
    };
    comment_lines(&comments) + &statement
}

/// A `StandardSqlDataType` as GoogleSQL writes it.
fn standard_type(ty: &Value) -> String {
    match ty["typeKind"].as_str().unwrap_or_default() {
        "ARRAY" => format!("ARRAY<{}>", standard_type(&ty["arrayElementType"])),
        "RANGE" => format!("RANGE<{}>", standard_type(&ty["rangeElementType"])),
        "STRUCT" => format!("STRUCT<{}>", typed_names(&ty["structType"]["fields"], "type")),
        kind => kind.to_owned(),
    }
}

/// `` `a` INT64, `b` STRING `` from a list of `{name, <key>: type}`.
fn typed_names(list: &Value, key: &str) -> String {
    let list: Vec<String> = items(list)
        .map(|item| {
            let name = text(&item["name"]).map(identifier).unwrap_or_default();
            format!("{name} {}", standard_type(&item[key])).trim_start().to_owned()
        })
        .collect();
    list.join(", ")
}

/// The statement that makes the `Routine` resource `routine`, named `name` (quoted, whole).
pub(crate) fn routine(routine: &Value, name: &str) -> String {
    let kind = routine["routineType"].as_str().unwrap_or_default();
    let procedure = kind == "PROCEDURE";
    let language = routine["language"].as_str().unwrap_or("SQL");
    let mut comments = Vec::new();
    let arguments: Vec<String> = items(&routine["arguments"])
        .map(|argument| {
            let mode = text(&argument["mode"]).filter(|mode| procedure && *mode != "MODE_UNSPECIFIED");
            let ty = match argument["argumentKind"].as_str() {
                Some("ANY_TYPE") => "ANY TYPE".to_owned(),
                Some("ANY_TABLE") => "ANY TABLE".to_owned(),
                Some("FIXED_TABLE") => format!("TABLE<{}>", typed_names(&argument["tableType"]["columns"], "type")),
                _ => standard_type(&argument["dataType"]),
            };
            let argument = identifier(argument["name"].as_str().unwrap_or_default());
            match mode {
                Some(mode) => format!("{mode} {argument} {ty}"),
                None => format!("{argument} {ty}"),
            }
        })
        .collect();
    let what = match kind {
        "PROCEDURE" => "PROCEDURE",
        "TABLE_VALUED_FUNCTION" => "TABLE FUNCTION",
        "AGGREGATE_FUNCTION" => "AGGREGATE FUNCTION",
        _ => "FUNCTION",
    };
    let mut out = format!("CREATE {what} {name}({})", arguments.join(", "));
    if routine["returnType"].is_object() {
        out.push_str(&format!("\nRETURNS {}", standard_type(&routine["returnType"])));
    }
    if routine["returnTableType"].is_object() {
        out.push_str(&format!("\nRETURNS TABLE<{}>", typed_names(&routine["returnTableType"]["columns"], "type")));
    }
    match routine["determinismLevel"].as_str() {
        Some("DETERMINISTIC") => out.push_str("\nDETERMINISTIC"),
        Some("NOT_DETERMINISTIC") => out.push_str("\nNOT DETERMINISTIC"),
        _ => {}
    }
    let remote = &routine["remoteFunctionOptions"];
    let spark = &routine["sparkOptions"];
    let mut list = Vec::new();
    if let Some(description) = text(&routine["description"]) {
        list.push(("description", literal(description)));
    }
    if routine["strictMode"] == true {
        list.push(("strict_mode", "true".into()));
    }
    if items(&routine["importedLibraries"]).next().is_some() {
        list.push(("library", strings(&routine["importedLibraries"])));
    }
    for key in ["pythonOptions", "externalRuntimeOptions", "dataGovernanceType", "securityMode"] {
        if routine.get(key).is_some_and(|value| !value.is_null()) {
            comments.push(format!("the routine has `{key}`, which is not written here"));
        }
    }
    let body = routine["definitionBody"].as_str().unwrap_or_default();
    if remote.is_object() {
        if let Some(through) = text(&remote["connection"]) {
            out.push_str(&format!("\nREMOTE WITH CONNECTION {}", connection_name(through)));
        }
        if let Some(endpoint) = text(&remote["endpoint"]) {
            list.push(("endpoint", literal(endpoint)));
        }
        if let Some(rows) = text(&remote["maxBatchingRows"]) {
            list.push(("max_batching_rows", rows.to_owned()));
        }
        if remote["userDefinedContext"].is_object() {
            comments.push("the remote function's user-defined context is not written here".into());
        }
    } else if spark.is_object() {
        comments.push("a stored procedure for Apache Spark: its files and properties are not written here".into());
        if let Some(through) = text(&spark["connection"]) {
            out.push_str(&format!("\nWITH CONNECTION {}", connection_name(through)));
        }
    }
    let written = options(list, ", ");
    let with_options = |out: &mut String| {
        if !written.is_empty() {
            out.push('\n');
            out.push_str(&written);
        }
    };
    match language {
        _ if remote.is_object() => with_options(&mut out),
        "SQL" if procedure => {
            with_options(&mut out);
            // The body as it is kept, with its `BEGIN` and `END` or without.
            let trimmed = body.trim().trim_end_matches(';').trim_end().to_ascii_uppercase();
            match trimmed.starts_with("BEGIN") && trimmed.ends_with("END") {
                true => out.push_str(&format!("\n{body}")),
                false => out.push_str(&format!("\nBEGIN\n{body}\nEND")),
            }
        }
        "SQL" => {
            with_options(&mut out);
            match kind {
                "TABLE_VALUED_FUNCTION" => out.push_str(&format!("\nAS\n{body}")),
                _ => out.push_str(&format!("\nAS (\n{body}\n)")),
            }
        }
        language => {
            let language = if language == "JAVASCRIPT" { "js".to_owned() } else { language.to_ascii_lowercase() };
            out.push_str(&format!("\nLANGUAGE {language}"));
            with_options(&mut out);
            if !body.is_empty() {
                // Raw, so that the code reads as it was written; a quoted literal when it holds the quotes.
                match body.contains("\"\"\"") || body.ends_with('"') || body.ends_with('\\') {
                    true => out.push_str(&format!("\nAS {}", literal(body))),
                    false => out.push_str(&format!("\nAS r\"\"\"\n{body}\n\"\"\"")),
                }
            }
        }
    }
    out.push(';');
    comment_lines(&comments) + &out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_foreign_key_bigquery_named_itself_is_written_without_its_name() {
        let key = |name: &str| {
            constraints(&json!({"tableConstraints": {"foreignKeys": [{"name": name,
                "referencedTable": {"projectId": "p", "datasetId": "d", "tableId": "o"},
                "columnReferences": [{"referencingColumn": "code", "referencedColumn": "id"}]}]}}))
        };
        let unnamed = "FOREIGN KEY (`code`) REFERENCES `p`.`d`.`o` (`id`) NOT ENFORCED";
        assert_eq!(key("fk$1"), [unnamed]);
        assert_eq!(key("to_orders"), [format!("CONSTRAINT `to_orders` {unnamed}")]);
    }

    #[test]
    fn a_table_is_written_with_all_the_resource_says() {
        let resource = json!({
            "type": "TABLE",
            "schema": {"fields": [
                {"name": "id", "type": "INTEGER", "mode": "REQUIRED", "description": "the \"key\"\nof it"},
                {"name": "code", "type": "STRING", "maxLength": "10", "collation": "und:ci", "defaultValueExpression": "'x'"},
                {"name": "prices", "type": "NUMERIC", "mode": "REPEATED", "precision": "10", "scale": "2"},
                {"name": "order", "type": "RECORD", "fields": [
                    {"name": "a", "type": "INTEGER", "mode": "REQUIRED"},
                    {"name": "b", "type": "STRING", "mode": "REPEATED", "description": "tags"}]},
                {"name": "made", "type": "TIMESTAMP", "policyTags": {"names": ["p"]}},
            ]},
            "tableConstraints": {"primaryKey": {"columns": ["id"]}, "foreignKeys": [{"name": "fk",
                "referencedTable": {"projectId": "p", "datasetId": "d", "tableId": "o"},
                "columnReferences": [{"referencingColumn": "code", "referencedColumn": "code"}]}]},
            "timePartitioning": {"type": "DAY", "field": "made", "expirationMs": "172800000"},
            "clustering": {"fields": ["id", "code"]},
            "description": "rows", "labels": {"team": "a"}, "requirePartitionFilter": true,
            "expirationTime": "1798761600000", "encryptionConfiguration": {"kmsKeyName": "k"},
        });
        assert_eq!(
            table(&resource, "`p`.`d`.`t`"),
            "-- column made has policy tags, which this statement does not set\n\
             CREATE TABLE `p`.`d`.`t`\n(\n  \
             `id` INT64 NOT NULL OPTIONS(description=\"the \\\"key\\\"\\nof it\"),\n  \
             `code` STRING(10) COLLATE \"und:ci\" DEFAULT 'x',\n  \
             `prices` ARRAY<NUMERIC(10, 2)>,\n  \
             `order` STRUCT<`a` INT64 NOT NULL, `b` ARRAY<STRING> OPTIONS(description=\"tags\")>,\n  \
             `made` TIMESTAMP,\n  \
             PRIMARY KEY (`id`) NOT ENFORCED,\n  \
             CONSTRAINT `fk` FOREIGN KEY (`code`) REFERENCES `p`.`d`.`o` (`code`) NOT ENFORCED\n)\n\
             PARTITION BY TIMESTAMP_TRUNC(`made`, DAY)\nCLUSTER BY `id`, `code`\n\
             OPTIONS(\n  description=\"rows\",\n  labels=[(\"team\", \"a\")],\n  \
             expiration_timestamp=TIMESTAMP \"2027-01-01T00:00:00Z\",\n  partition_expiration_days=2,\n  \
             require_partition_filter=true,\n  kms_key_name=\"k\"\n);"
        );
    }

    #[test]
    fn views_external_tables_and_snapshots_are_written_as_what_they_are() {
        let field = |name: &str| json!({"name": name, "type": "INTEGER"});
        let view = json!({"type": "VIEW", "view": {"query": "SELECT 1 AS a"}, "schema": {"fields": [field("a")]}});
        assert_eq!(table(&view, "`v`"), "CREATE VIEW `v`\nAS\nSELECT 1 AS a;");
        let materialized = json!({"type": "MATERIALIZED_VIEW", "clustering": {"fields": ["a"]},
            "materializedView": {"query": "SELECT a FROM t", "enableRefresh": false, "refreshIntervalMs": "1800000"}});
        assert_eq!(
            table(&materialized, "`m`"),
            "CREATE MATERIALIZED VIEW `m`\nCLUSTER BY `a`\nOPTIONS(\n  enable_refresh=false,\n  refresh_interval_minutes=30\n)\nAS\nSELECT a FROM t;"
        );
        let external = json!({"type": "EXTERNAL", "schema": {"fields": [field("a")]}, "externalDataConfiguration": {
            "sourceFormat": "CSV", "sourceUris": ["gs://b/f"], "connectionId": "projects/p/locations/eu/connections/c",
            "csvOptions": {"skipLeadingRows": "1", "fieldDelimiter": ";"}, "bigtableOptions": {}}});
        assert_eq!(
            table(&external, "`e`"),
            "-- the external data configuration also has `bigtableOptions`, which is not written here\n\
             CREATE EXTERNAL TABLE `e`\n(\n  `a` INT64\n)\nWITH CONNECTION `p.eu.c`\nOPTIONS(\n  format=\"CSV\",\n  \
             uris=[\"gs://b/f\"],\n  field_delimiter=\";\",\n  skip_leading_rows=1\n);"
        );
        let snapshot = json!({"type": "SNAPSHOT", "snapshotDefinition": {
            "baseTableReference": {"projectId": "p", "datasetId": "d", "tableId": "t"}, "snapshotTime": "2027-01-01T00:00:00Z"}});
        assert_eq!(table(&snapshot, "`s`"), "CREATE SNAPSHOT TABLE `s`\nCLONE `p`.`d`.`t`\nFOR SYSTEM_TIME AS OF TIMESTAMP \"2027-01-01T00:00:00Z\";");
    }

    #[test]
    fn a_routine_is_written_from_its_resource() {
        let ty = |kind: &str| json!({"typeKind": kind});
        let scalar = json!({"routineType": "SCALAR_FUNCTION", "language": "SQL", "definitionBody": "x + 1",
            "arguments": [{"name": "x", "dataType": ty("INT64")}, {"name": "y", "argumentKind": "ANY_TYPE"}],
            "returnType": ty("INT64"), "description": "adds"});
        assert_eq!(
            routine(&scalar, "`f`"),
            "CREATE FUNCTION `f`(`x` INT64, `y` ANY TYPE)\nRETURNS INT64\nOPTIONS(description=\"adds\")\nAS (\nx + 1\n);"
        );
        let script = json!({"routineType": "PROCEDURE", "definitionBody": "BEGIN\n  SELECT 1;\nEND", "strictMode": true,
            "arguments": [{"name": "n", "mode": "INOUT", "dataType": {"typeKind": "ARRAY", "arrayElementType": {"typeKind": "STRING"}}}]});
        assert_eq!(
            routine(&script, "`p`"),
            "CREATE PROCEDURE `p`(INOUT `n` ARRAY<STRING>)\nOPTIONS(strict_mode=true)\nBEGIN\n  SELECT 1;\nEND;"
        );
        let mut bare = script.clone();
        bare["definitionBody"] = "SELECT 1;".into();
        assert!(routine(&bare, "`p`").ends_with("\nBEGIN\nSELECT 1;\nEND;"));
        let rows = json!({"routineType": "TABLE_VALUED_FUNCTION", "definitionBody": "SELECT 1 AS a",
            "returnTableType": {"columns": [{"name": "a", "type": ty("INT64")}]}});
        assert_eq!(routine(&rows, "`t`"), "CREATE TABLE FUNCTION `t`()\nRETURNS TABLE<`a` INT64>\nAS\nSELECT 1 AS a;");
        let script = json!({"routineType": "SCALAR_FUNCTION", "language": "JAVASCRIPT", "definitionBody": "return 1;",
            "returnType": ty("FLOAT64"), "determinismLevel": "DETERMINISTIC", "importedLibraries": ["gs://b/l.js"]});
        assert_eq!(
            routine(&script, "`j`"),
            "CREATE FUNCTION `j`()\nRETURNS FLOAT64\nDETERMINISTIC\nLANGUAGE js\nOPTIONS(library=[\"gs://b/l.js\"])\nAS r\"\"\"\nreturn 1;\n\"\"\";"
        );
    }

    #[test]
    fn partitioning_is_written_as_create_table_writes_it() {
        let written = |mut table: Value, kind: &str| {
            table["schema"] = json!({"fields": [{"name": "at", "type": kind}]});
            partitioning(&table).map(|(_, definition)| definition).unwrap_or_default()
        };
        let by = |unit: &str| json!({"timePartitioning": {"type": unit, "field": "at"}});
        assert_eq!(written(by("DAY"), "DATE"), "PARTITION BY `at`");
        assert_eq!(written(by("MONTH"), "DATE"), "PARTITION BY DATE_TRUNC(`at`, MONTH)");
        assert_eq!(written(by("HOUR"), "DATETIME"), "PARTITION BY DATETIME_TRUNC(`at`, HOUR)");
        assert_eq!(written(by("DAY"), "TIMESTAMP"), "PARTITION BY TIMESTAMP_TRUNC(`at`, DAY)");
        assert_eq!(written(json!({"timePartitioning": {"type": "DAY"}}), "DATE"), "PARTITION BY _PARTITIONDATE");
        let range = json!({"rangePartitioning": {"field": "at", "range": {"start": "0", "end": "100", "interval": "10"}}});
        assert_eq!(written(range, "INTEGER"), "PARTITION BY RANGE_BUCKET(`at`, GENERATE_ARRAY(0, 100, 10))");
        assert_eq!(written(json!({}), "DATE"), "");
    }
}
