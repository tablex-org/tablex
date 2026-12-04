//! Catalog queries over the metadata session, shared by the navigator, `describe_object` and the
//! mutation code. Every name is bound (`:1`, `:2`, ...) or a quoted identifier; the `ALL_*`
//! views are read, so a user sees what the user may see.
//!
//! Oracle folds an unquoted name to upper case, so the names in the catalog are upper case
//! unless the object was created with a quoted name. A request names an object the way the
//! navigator printed it; [`resolve`] also finds the object by the unquoted spelling a user
//! types (`items` for `ITEMS`) when no object has exactly that name.

use crate::conn::{int, map_error, opt_text, rows, text, Area};
use engine_driver_kit::api::sql::TableColumn;
use engine_driver_kit::BackendError;
use oracledb::{Connection, Row};

/// The schema a connection means when a request names none.
pub(crate) fn current_schema(connection: &Connection, area: Area) -> Result<String, BackendError> {
    let found = rows(connection, area, "SELECT SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') FROM dual", &[])?;
    found
        .first()
        .and_then(|row| opt_text(row, 0))
        .ok_or_else(|| BackendError::with_code(area.failed(), "the server did not name the current schema"))
}

/// The container (PDB) or database the session is in.
pub(crate) fn current_database(connection: &Connection, area: Area) -> Result<String, BackendError> {
    let found = rows(connection, area, "SELECT SYS_CONTEXT('USERENV', 'CON_NAME') FROM dual", &[])?;
    found
        .first()
        .and_then(|row| opt_text(row, 0))
        .ok_or_else(|| BackendError::with_code(area.failed(), "the server did not name its database"))
}

/// The user whose name is `schema`, or whose name is `schema` in upper case when no user has
/// exactly that name; the current schema when none is given.
pub(crate) fn resolve_schema(connection: &Connection, area: Area, schema: Option<&str>) -> Result<String, BackendError> {
    let Some(schema) = schema.filter(|schema| !schema.is_empty()) else {
        return current_schema(connection, area);
    };
    let found = rows(
        connection,
        area,
        "SELECT username FROM all_users WHERE username IN (:1, :2) ORDER BY CASE WHEN username = :3 THEN 0 ELSE 1 END",
        &[schema, &schema.to_uppercase(), schema],
    )?;
    Ok(found.first().map_or_else(|| schema.to_owned(), |row| text(row, 0)))
}

/// `(owner, name)` of the table, view or materialized view `object` of `schema`; `None` when
/// there is none.
pub(crate) fn resolve(
    connection: &Connection,
    area: Area,
    schema: Option<&str>,
    object: &str,
) -> Result<Option<(String, String, String)>, BackendError> {
    let owner = resolve_schema(connection, area, schema)?;
    let found = rows(
        connection,
        area,
        "SELECT object_name, object_type FROM all_objects \
         WHERE owner = :1 AND object_type IN ('TABLE', 'VIEW', 'MATERIALIZED VIEW') AND object_name IN (:2, :3) \
         ORDER BY CASE WHEN object_name = :4 THEN 0 ELSE 1 END, CASE object_type WHEN 'MATERIALIZED VIEW' THEN 1 ELSE 0 END",
        &[&owner, object, &object.to_uppercase(), object],
    )?;
    Ok(found
        .first()
        .map(|row| (owner.clone(), text(row, 0), text(row, 1))))
}

/// What `ALL_TAB_COLS` says about one column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ColumnInfo {
    pub name: String,
    pub data_type: String,
    /// The type's own name (`NUMBER`, `TIMESTAMP(6) WITH TIME ZONE`, ...).
    pub base_type: String,
    pub nullable: bool,
    pub primary_key: bool,
    pub identity: bool,
    pub generated: bool,
    pub default: Option<String>,
    pub comment: Option<String>,
    /// A user-defined type (object, collection, `XMLTYPE`): not writable through text.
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
            default_expression: self.default.clone(),
            auto_increment: Some(self.identity),
            comment: self.comment.clone(),
            attributes: None,
        }
    }
}

/// The type as `CREATE TABLE` writes it.
pub(crate) fn display_type(
    data_type: &str,
    data_length: i64,
    char_length: i64,
    char_used: &str,
    precision: Option<i64>,
    scale: Option<i64>,
) -> String {
    match data_type {
        "VARCHAR2" | "CHAR" if char_used == "C" => format!("{data_type}({char_length} CHAR)"),
        "VARCHAR2" | "CHAR" | "RAW" | "UROWID" => format!("{data_type}({data_length})"),
        "NVARCHAR2" | "NCHAR" => format!("{data_type}({char_length})"),
        "NUMBER" => match (precision, scale) {
            (None, None) => "NUMBER".into(),
            (Some(precision), Some(0) | None) => format!("NUMBER({precision})"),
            (Some(precision), Some(scale)) => format!("NUMBER({precision},{scale})"),
            (None, Some(scale)) => format!("NUMBER(*,{scale})"),
        },
        "FLOAT" => match precision {
            Some(126) | None => "FLOAT".into(),
            Some(precision) => format!("FLOAT({precision})"),
        },
        other => other.to_owned(),
    }
}

/// Which columns a [`columns_sql`] statement selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ColumnScope {
    /// One object: `:1` is its owner, `:2` its name.
    Object,
    /// Every table and view of the owner `:1`, by binary table name then `column_id`, at most
    /// `limit` columns, after the column `:2` (a table name), `:3` (the same) and `:4` (its
    /// `column_id`, as text) when `after`. The two extra cells are the table name and the
    /// `column_id`.
    Schema { after: bool, limit: usize },
}

/// The statement behind [`columns`] and [`schema_columns`]: the same select list (cells 0 to 14)
/// for both, so a column is the same whichever way it was asked for.
pub(crate) fn columns_sql(scope: ColumnScope) -> String {
    let (filter, order, limit) = match scope {
        ColumnScope::Object => (
            "c.owner = :1 AND c.table_name = :2".to_owned(),
            "ORDER BY c.column_id".to_owned(),
            String::new(),
        ),
        ColumnScope::Schema { after, limit } => (
            format!(
                "c.owner = :1 AND c.table_name IN (SELECT o.object_name FROM all_objects o WHERE o.owner = c.owner \
                 AND o.object_type IN ('TABLE', 'VIEW') AND o.object_name NOT LIKE 'BIN$%' \
                 AND NOT EXISTS (SELECT 1 FROM all_mviews m WHERE m.owner = o.owner AND m.mview_name = o.object_name)){}",
                if after {
                    " AND (c.table_name > :2 OR (c.table_name = :3 AND c.column_id > TO_NUMBER(:4)))"
                } else {
                    ""
                }
            ),
            "ORDER BY c.table_name, c.column_id".to_owned(),
            format!(" FETCH FIRST {limit} ROWS ONLY"),
        ),
    };
    let extra = match scope {
        ColumnScope::Object => "",
        ColumnScope::Schema { .. } => ", c.table_name, c.column_id",
    };
    format!(
        "SELECT c.column_name, c.data_type, c.data_length, c.char_length, c.char_used, c.data_precision, \
           c.data_scale, c.nullable, c.data_default, c.virtual_column, c.identity_column, cc.comments, \
           CASE WHEN EXISTS (SELECT 1 FROM all_constraints k JOIN all_cons_columns kc \
                 ON kc.owner = k.owner AND kc.constraint_name = k.constraint_name \
                 WHERE k.constraint_type = 'P' AND k.owner = c.owner AND k.table_name = c.table_name \
                 AND kc.column_name = c.column_name) THEN 1 ELSE 0 END, \
           c.data_type_owner, c.data_type{extra} \
         FROM all_tab_cols c \
         LEFT JOIN all_col_comments cc ON cc.owner = c.owner AND cc.table_name = c.table_name AND cc.column_name = c.column_name \
         WHERE {filter} AND c.hidden_column = 'NO' \
         {order}{limit}"
    )
}

pub(crate) fn column_info(row: &Row) -> ColumnInfo {
    let data_type = text(row, 1);
    let precision = opt_text(row, 5).and_then(|value| value.parse().ok());
    let scale = opt_text(row, 6).and_then(|value| value.parse().ok());
    ColumnInfo {
        name: text(row, 0),
        data_type: display_type(&data_type, int(row, 2), int(row, 3), &text(row, 4), precision, scale),
        base_type: data_type,
        nullable: text(row, 7) == "Y",
        default: opt_text(row, 8)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("null")),
        generated: text(row, 9) == "YES",
        identity: text(row, 10) == "YES",
        comment: opt_text(row, 11).filter(|comment| !comment.is_empty()),
        primary_key: int(row, 12) != 0,
        user_type: opt_text(row, 13).is_some(),
    }
}

/// Columns of a table or view in ordinal order; empty when it does not exist.
pub(crate) fn columns(connection: &Connection, area: Area, owner: &str, object: &str) -> Result<Vec<ColumnInfo>, BackendError> {
    Ok(rows(connection, area, &columns_sql(ColumnScope::Object), &[owner, object])?
        .iter()
        .map(column_info)
        .collect())
}

/// One page of the columns of every table and view of a schema: `(table, column_id, column)`, at
/// most `limit` of them, by binary table name then `column_id`, after `after` when given.
pub(crate) fn schema_columns(
    connection: &Connection,
    area: Area,
    owner: &str,
    after: Option<(&str, i64)>,
    limit: usize,
) -> Result<Vec<(String, i64, ColumnInfo)>, BackendError> {
    let sql = columns_sql(ColumnScope::Schema { after: after.is_some(), limit });
    let column_id = after.map(|(_, column_id)| column_id.to_string());
    let mut params = vec![owner];
    if let (Some((table, _)), Some(column_id)) = (after, column_id.as_deref()) {
        params.extend([table, table, column_id]);
    }
    Ok(rows(connection, area, &sql, &params)?
        .iter()
        .map(|row| (text(row, 14), int(row, 15), column_info(row)))
        .collect())
}

/// Runs a statement that returns no rows on the metadata session.
pub(crate) fn run(connection: &Connection, area: Area, sql: &str) -> Result<(), BackendError> {
    connection.execute(sql, &[]).map(|_| ()).map_err(|error| map_error(area, &error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_print_the_way_create_table_writes_them() {
        assert_eq!(display_type("VARCHAR2", 30, 30, "B", None, None), "VARCHAR2(30)");
        assert_eq!(display_type("VARCHAR2", 120, 30, "C", None, None), "VARCHAR2(30 CHAR)");
        assert_eq!(display_type("NVARCHAR2", 20, 10, "C", None, None), "NVARCHAR2(10)");
        assert_eq!(display_type("NUMBER", 22, 0, "", None, None), "NUMBER");
        assert_eq!(display_type("NUMBER", 22, 0, "", Some(10), Some(0)), "NUMBER(10)");
        assert_eq!(display_type("NUMBER", 22, 0, "", Some(12), Some(3)), "NUMBER(12,3)");
        assert_eq!(display_type("NUMBER", 22, 0, "", None, Some(0)), "NUMBER(*,0)");
        assert_eq!(display_type("FLOAT", 22, 0, "", Some(126), None), "FLOAT");
        assert_eq!(display_type("FLOAT", 22, 0, "", Some(24), None), "FLOAT(24)");
        assert_eq!(display_type("RAW", 8, 0, "", None, None), "RAW(8)");
        assert_eq!(display_type("TIMESTAMP(6) WITH TIME ZONE", 13, 0, "", None, None), "TIMESTAMP(6) WITH TIME ZONE");
        assert_eq!(display_type("CLOB", 4000, 0, "", None, None), "CLOB");
    }

    #[test]
    fn both_column_statements_share_the_select_list() {
        let one = columns_sql(ColumnScope::Object);
        let all = columns_sql(ColumnScope::Schema { after: false, limit: 50 });
        let list = |sql: &str| sql[sql.find("c.column_name").unwrap()..sql.find(" FROM ").unwrap()].to_owned();
        assert_eq!(list(&all).trim_end_matches(", c.table_name, c.column_id"), list(&one));
        assert!(one.ends_with("ORDER BY c.column_id"), "{one}");
        assert!(all.ends_with("ORDER BY c.table_name, c.column_id FETCH FIRST 50 ROWS ONLY"), "{all}");
        let next = columns_sql(ColumnScope::Schema { after: true, limit: 5 });
        assert!(next.contains("c.table_name > :2"), "{next}");
        assert!(next.contains("c.column_id > TO_NUMBER(:4)"), "{next}");
    }
}
