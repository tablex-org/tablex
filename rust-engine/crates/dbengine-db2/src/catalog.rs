//! Catalog queries over the metadata session, shared by the navigator, `describe_object` and the
//! mutation code. They read `SYSCAT`, so a user sees what the user may see. Names are spliced as
//! escaped literals ([`lit`]) or quoted identifiers: the client has no bound parameters yet.
//!
//! Db2 folds an unquoted name to upper case, so the names in the catalog are upper case unless
//! the object was created with a quoted name. A request names an object the way the navigator
//! printed it; [`resolve`] also finds the object by the unquoted spelling a user types (`items` for
//! `ITEMS`) when no object has exactly that name.

use crate::conn::{int, lit, opt_text, rows, text, Area, Row};
use engine_driver_kit::api::sql::TableColumn;
use engine_driver_kit::BackendError;
use engine_drda::Connection;

/// The schema a connection means when a request names none.
pub(crate) fn current_schema(connection: &mut Connection, area: Area) -> Result<String, BackendError> {
    let found = rows(connection, area, "VALUES CURRENT SCHEMA")?;
    found
        .first()
        .and_then(|row| opt_text(row, 0))
        .map(|name| name.trim_end().to_owned())
        .ok_or_else(|| BackendError::with_code(area.failed(), "the server did not name the current schema"))
}

/// The database the session is connected to.
pub(crate) fn current_database(connection: &mut Connection, area: Area) -> Result<String, BackendError> {
    let found = rows(connection, area, "VALUES CURRENT SERVER")?;
    found
        .first()
        .and_then(|row| opt_text(row, 0))
        .map(|name| name.trim_end().to_owned())
        .ok_or_else(|| BackendError::with_code(area.failed(), "the server did not name its database"))
}

/// The schema whose name is `schema`, or whose name is `schema` in upper case when no schema has
/// exactly that name; the current schema when none is given.
pub(crate) fn resolve_schema(connection: &mut Connection, area: Area, schema: Option<&str>) -> Result<String, BackendError> {
    let Some(schema) = schema.filter(|schema| !schema.is_empty()) else {
        return current_schema(connection, area);
    };
    let found = rows(
        connection,
        area,
        &format!(
            "SELECT schemaname FROM syscat.schemata WHERE schemaname IN ({}, {}) \
             ORDER BY CASE WHEN schemaname = {} THEN 0 ELSE 1 END FETCH FIRST 1 ROW ONLY",
            lit(schema),
            lit(&schema.to_uppercase()),
            lit(schema)
        ),
    )?;
    Ok(found.first().map_or_else(|| schema.to_owned(), |row| text(row, 0)))
}

/// A table-like catalog object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Object {
    pub schema: String,
    pub name: String,
    /// `T` table, `V` view, `S` materialized query table, `A` alias.
    pub kind: char,
    /// What an alias stands for, as `(schema, name)`.
    pub base: Option<(String, String)>,
}

/// The table, view, materialized query table or alias `object` of `schema`; `None` when there is
/// none.
pub(crate) fn resolve(
    connection: &mut Connection,
    area: Area,
    schema: Option<&str>,
    object: &str,
) -> Result<Option<Object>, BackendError> {
    let owner = resolve_schema(connection, area, schema)?;
    let found = rows(
        connection,
        area,
        &format!(
            "SELECT tabname, type, base_tabschema, base_tabname FROM syscat.tables \
             WHERE tabschema = {} AND type IN ('T', 'V', 'S', 'A') AND tabname IN ({}, {}) \
             ORDER BY CASE WHEN tabname = {} THEN 0 ELSE 1 END FETCH FIRST 1 ROW ONLY",
            lit(&owner),
            lit(object),
            lit(&object.to_uppercase()),
            lit(object)
        ),
    )?;
    Ok(found.first().map(|row| Object {
        schema: owner.clone(),
        name: text(row, 0),
        kind: text(row, 1).chars().next().unwrap_or('T'),
        base: opt_text(row, 2).zip(opt_text(row, 3)),
    }))
}

/// `column`, a LOB the catalog declares NOT NULL (`VIEWS.TEXT`, `TRIGGERS.TEXT`, `CHECKS.TEXT`), as an
/// expression that may be NULL. The result column is then nullable, so its out-of-row value starts with a
/// null indicator that `engine-drda` strips; `engine-drda` also reads a NOT NULL column (no indicator in
/// front of the value), so this is not needed to get the right bytes. It only turns an empty text into NULL.
pub(crate) fn lob(column: &str) -> String {
    format!("NULLIF({column}, '')")
}

/// What `SYSCAT.COLUMNS` says about one column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ColumnInfo {
    pub name: String,
    pub data_type: String,
    /// The type's own name (`INTEGER`, `TIMESTAMP`, `VARCHAR`, ...); a user-defined type is
    /// `"SCHEMA"."NAME"`.
    pub base_type: String,
    pub nullable: bool,
    pub primary_key: bool,
    pub identity: bool,
    /// `GENERATED ALWAYS` or a generated expression.
    pub generated: bool,
    /// `A` always, `D` by default, or none.
    pub generated_kind: Option<char>,
    /// The expression of a generated column (`AS (ID * 2)`).
    pub generated_text: Option<String>,
    pub default: Option<String>,
    pub comment: Option<String>,
    /// A user-defined type (distinct, structured, row, array): not writable through text.
    pub user_type: bool,
}

impl ColumnInfo {
    pub(crate) fn detail(&self) -> TableColumn {
        TableColumn {
            name: self.name.clone(),
            data_type: self.data_type.clone(),
            nullable: self.nullable,
            primary_key: self.primary_key,
            is_generated: Some(self.generated),
            default_expression: self.default.clone().or_else(|| self.generated_text.clone()),
            auto_increment: Some(self.identity),
            comment: self.comment.clone(),
            attributes: None,
        }
    }
}

/// The type as `CREATE TABLE` writes it.
pub(crate) fn display_type(
    type_schema: &str,
    type_name: &str,
    length: i64,
    scale: i64,
    units: &str,
    units_length: i64,
    codepage: i64,
) -> String {
    if type_schema != "SYSIBM" {
        let mut out = String::new();
        crate::sql::push_qualified(&mut out, Some(type_schema), type_name);
        return out;
    }
    match type_name {
        "CHARACTER" | "VARCHAR" => {
            let size = if units == "CODEUNITS32" {
                format!("{units_length} CODEUNITS32")
            } else {
                length.to_string()
            };
            let bit = if codepage == 0 { " FOR BIT DATA" } else { "" };
            format!("{type_name}({size}){bit}")
        }
        "LONG VARCHAR" if codepage == 0 => "LONG VARCHAR FOR BIT DATA".into(),
        "GRAPHIC" | "VARGRAPHIC" | "BINARY" | "VARBINARY" | "BLOB" | "CLOB" | "DBCLOB" => format!("{type_name}({length})"),
        "DECIMAL" => format!("DECIMAL({length},{scale})"),
        "DECFLOAT" => format!("DECFLOAT({})", if length <= 8 { 16 } else { 34 }),
        "TIMESTAMP" => format!("TIMESTAMP({scale})"),
        other => other.to_owned(),
    }
}

/// Which columns a [`columns_sql`] statement selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ColumnScope<'a> {
    /// One object: the schema and name.
    Object { schema: &'a str, name: &'a str },
    /// Every table and view of the schema, by table name then column number, at most `limit`
    /// columns, after `(table, colno)` when given. The two extra cells are the table name and the
    /// column number.
    Schema {
        schema: &'a str,
        after: Option<(&'a str, i64)>,
        limit: usize,
    },
}

/// The statement behind [`columns`] and [`schema_columns`]: the same select list (cells 0 to 14)
/// for both, so a column is the same whichever way it was asked for.
pub(crate) fn columns_sql(scope: ColumnScope<'_>) -> String {
    let (filter, order, limit, extra) = match scope {
        ColumnScope::Object { schema, name } => (
            format!("c.tabschema = {} AND c.tabname = {}", lit(schema), lit(name)),
            "ORDER BY c.colno".to_owned(),
            String::new(),
            "",
        ),
        ColumnScope::Schema { schema, after, limit } => (
            format!(
                "c.tabschema = {} AND c.tabname IN (SELECT t.tabname FROM syscat.tables t \
                 WHERE t.tabschema = c.tabschema AND t.type IN ('T', 'V')){}",
                lit(schema),
                match after {
                    Some((table, colno)) => format!(
                        " AND (c.tabname > {0} OR (c.tabname = {0} AND c.colno > {colno}))",
                        lit(table)
                    ),
                    None => String::new(),
                }
            ),
            "ORDER BY c.tabname, c.colno".to_owned(),
            format!(" FETCH FIRST {limit} ROWS ONLY"),
            ", c.tabname, c.colno",
        ),
    };
    format!(
        "SELECT c.colname, c.typeschema, c.typename, c.length, c.scale, c.typestringunits, c.stringunitslength, \
           c.codepage, c.nulls, c.\"DEFAULT\", c.identity, c.generated, c.text, c.remarks, c.keyseq{extra} \
         FROM syscat.columns c WHERE {filter} AND c.hidden <> 'S' {order}{limit}"
    )
}

pub(crate) fn column_info(row: &Row) -> ColumnInfo {
    // TYPESCHEMA is a CHAR: padded to its width.
    let type_schema = text(row, 1).trim().to_owned();
    let type_name = text(row, 2).trim().to_owned();
    let generated_kind = text(row, 11).trim().chars().next();
    ColumnInfo {
        name: text(row, 0),
        data_type: display_type(
            &type_schema,
            &type_name,
            int(row, 3),
            int(row, 4),
            text(row, 5).trim(),
            int(row, 6),
            int(row, 7),
        ),
        user_type: type_schema != "SYSIBM",
        base_type: if type_schema == "SYSIBM" {
            type_name
        } else {
            format!("{type_schema}.{type_name}")
        },
        nullable: text(row, 8).trim() == "Y",
        default: opt_text(row, 9)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("null")),
        identity: text(row, 10).trim() == "Y",
        generated: generated_kind == Some('A'),
        generated_text: (generated_kind == Some('A') && text(row, 10).trim() != "Y")
            .then(|| text(row, 12).trim().to_owned())
            .filter(|value| !value.is_empty()),
        generated_kind,
        comment: opt_text(row, 13).filter(|comment| !comment.is_empty()),
        primary_key: opt_text(row, 14).is_some(),
    }
}

/// Columns of a table or view in ordinal order; empty when it does not exist.
pub(crate) fn columns(
    connection: &mut Connection,
    area: Area,
    schema: &str,
    object: &str,
) -> Result<Vec<ColumnInfo>, BackendError> {
    Ok(rows(connection, area, &columns_sql(ColumnScope::Object { schema, name: object }))?
        .iter()
        .map(column_info)
        .collect())
}

/// The columns of an object: of the table an alias stands for, else its own.
pub(crate) fn object_columns(
    connection: &mut Connection,
    area: Area,
    object: &Object,
) -> Result<Vec<ColumnInfo>, BackendError> {
    let (mut schema, mut name) = (object.schema.clone(), object.name.clone());
    let mut base = object.base.clone();
    // An alias may stand for another alias; the chain is short.
    for _ in 0..8 {
        let Some((base_schema, base_name)) = base.take() else { break };
        let found = rows(
            connection,
            area,
            &format!(
                "SELECT type, base_tabschema, base_tabname FROM syscat.tables WHERE tabschema = {} AND tabname = {}",
                lit(&base_schema),
                lit(&base_name)
            ),
        )?;
        base = found
            .first()
            .filter(|row| text(row, 0).trim() == "A")
            .and_then(|row| opt_text(row, 1).zip(opt_text(row, 2)));
        (schema, name) = (base_schema, base_name);
    }
    columns(connection, area, &schema, &name)
}

/// One page of the columns of every table and view of a schema: `(table, colno, column)`, at most
/// `limit` of them, by table name then column number, after `after` when given.
pub(crate) fn schema_columns(
    connection: &mut Connection,
    area: Area,
    schema: &str,
    after: Option<(&str, i64)>,
    limit: usize,
) -> Result<Vec<(String, i64, ColumnInfo)>, BackendError> {
    let sql = columns_sql(ColumnScope::Schema { schema, after, limit });
    Ok(rows(connection, area, &sql)?
        .iter()
        .map(|row| (text(row, 15), int(row, 16), column_info(row)))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_print_the_way_create_table_writes_them() {
        let t = |name: &str, length, scale, units: &str, chars, codepage| display_type("SYSIBM", name, length, scale, units, chars, codepage);
        assert_eq!(t("VARCHAR", 30, 0, "OCTETS", 30, 1208), "VARCHAR(30)");
        assert_eq!(t("VARCHAR", 40, 0, "CODEUNITS32", 10, 1208), "VARCHAR(10 CODEUNITS32)");
        assert_eq!(t("CHARACTER", 3, 0, "", 0, 0), "CHARACTER(3) FOR BIT DATA");
        assert_eq!(t("DECIMAL", 10, 2, "", 0, 0), "DECIMAL(10,2)");
        assert_eq!(t("DECFLOAT", 8, 0, "", 0, 0), "DECFLOAT(16)");
        assert_eq!(t("DECFLOAT", 16, 0, "", 0, 0), "DECFLOAT(34)");
        assert_eq!(t("TIMESTAMP", 12, 9, "", 0, 0), "TIMESTAMP(9)");
        assert_eq!(t("CLOB", 1_048_576, 0, "OCTETS", 1_048_576, 1208), "CLOB(1048576)");
        assert_eq!(t("INTEGER", 4, 0, "", 0, 0), "INTEGER");
        assert_eq!(display_type("APP", "MONEY", 0, 0, "", 0, 0), "\"APP\".\"MONEY\"");
    }

    #[test]
    fn both_column_statements_share_the_select_list() {
        let one = columns_sql(ColumnScope::Object { schema: "S", name: "T" });
        let all = columns_sql(ColumnScope::Schema { schema: "S", after: None, limit: 50 });
        let list = |sql: &str| sql[sql.find("c.colname").unwrap()..sql.find(" FROM ").unwrap()].to_owned();
        assert_eq!(list(&all).trim_end_matches(", c.tabname, c.colno"), list(&one));
        assert!(one.contains("c.tabschema = 'S' AND c.tabname = 'T'") && one.ends_with("ORDER BY c.colno"), "{one}");
        assert!(all.ends_with("ORDER BY c.tabname, c.colno FETCH FIRST 50 ROWS ONLY"), "{all}");
        let next = columns_sql(ColumnScope::Schema { schema: "S", after: Some(("O'B", 3)), limit: 5 });
        assert!(next.contains("c.tabname > 'O''B'") && next.contains("c.colno > 3"), "{next}");
    }
}
