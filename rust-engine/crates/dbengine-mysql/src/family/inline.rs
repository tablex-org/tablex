//! The catalog connection for a server that cannot prepare statements.
//!
//! The driver reads the catalog with prepared statements (`?` placeholders). Apache Doris prepares a `SELECT` of one row by key
//! and refuses every other (`Only support prepare SelectStmt point query now`), so a connection whose preset says so
//! (`MyQuirks::no_prepared_statements`) sends the same statements as text, each `?` replaced by its value as a SQL literal
//! (`Value::as_sql`). The statements are the driver's own: a `?` in them is always a placeholder.
//!
//! [`MetaConn`] has `exec` and `exec_first` of its own, so every catalog call written as `conn.exec(sql, params)` goes through it
//! without a change; anything else reaches the connection through `Deref`.

use mysql_async::prelude::{FromRow, Queryable, StatementLike};
use mysql_async::{Conn, Params};
use std::ops::{Deref, DerefMut};

/// A catalog connection, and whether it sends the values inline.
pub(super) struct MetaConn<'a> {
    conn: &'a mut Conn,
    inline: bool,
}

impl<'a> MetaConn<'a> {
    pub(super) fn new(conn: &'a mut Conn, inline: bool) -> Self {
        Self { conn, inline }
    }

    pub(super) async fn exec<T, S, P>(&mut self, statement: S, params: P) -> mysql_async::Result<Vec<T>>
    where
        S: StatementLike + AsRef<str> + Send + Sync,
        P: Into<Params> + Send,
        T: FromRow + Send + 'static,
    {
        exec_on(self.conn, self.inline, statement, params).await
    }

    pub(super) async fn exec_first<T, S, P>(&mut self, statement: S, params: P) -> mysql_async::Result<Option<T>>
    where
        S: StatementLike + AsRef<str> + Send + Sync,
        P: Into<Params> + Send,
        T: FromRow + Send + 'static,
    {
        exec_first_on(self.conn, self.inline, statement, params).await
    }
}

/// `conn.exec`, or the statement as text with the values inline when `inline`.
pub(super) async fn exec_on<T, S, P>(conn: &mut Conn, inline: bool, statement: S, params: P) -> mysql_async::Result<Vec<T>>
where
    S: StatementLike + AsRef<str> + Send + Sync,
    P: Into<Params> + Send,
    T: FromRow + Send + 'static,
{
    if inline {
        conn.query(inline_values(statement.as_ref(), params.into())).await
    } else {
        conn.exec(statement, params).await
    }
}

/// `conn.exec_first`, or the statement as text with the values inline when `inline`.
pub(super) async fn exec_first_on<T, S, P>(conn: &mut Conn, inline: bool, statement: S, params: P) -> mysql_async::Result<Option<T>>
where
    S: StatementLike + AsRef<str> + Send + Sync,
    P: Into<Params> + Send,
    T: FromRow + Send + 'static,
{
    if inline {
        conn.query_first(inline_values(statement.as_ref(), params.into())).await
    } else {
        conn.exec_first(statement, params).await
    }
}

/// `conn.exec_drop`, or the statement as text with the values inline when `inline`.
pub(super) async fn exec_drop_on<S, P>(conn: &mut Conn, inline: bool, statement: S, params: P) -> mysql_async::Result<()>
where
    S: StatementLike + AsRef<str> + Send + Sync,
    P: Into<Params> + Send,
{
    if inline {
        conn.query_drop(inline_values(statement.as_ref(), params.into())).await
    } else {
        conn.exec_drop(statement, params).await
    }
}

impl Deref for MetaConn<'_> {
    type Target = Conn;

    fn deref(&self) -> &Conn {
        self.conn
    }
}

impl DerefMut for MetaConn<'_> {
    fn deref_mut(&mut self) -> &mut Conn {
        self.conn
    }
}

/// `sql` with each `?` replaced, in order, by the next value as a SQL literal. A `?` with no value left stays.
pub(super) fn inline_values(sql: &str, params: Params) -> String {
    let mut values = match params {
        Params::Positional(values) => values,
        Params::Empty | Params::Named(_) => Vec::new(),
    }
    .into_iter();
    let mut out = String::with_capacity(sql.len() + 16);
    for ch in sql.chars() {
        let value = if ch == '?' { values.next() } else { None };
        match value {
            Some(value) => out.push_str(&value.as_sql(false)),
            None => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use mysql_async::Value;

    #[test]
    fn values_replace_the_placeholders_in_order_as_sql_literals() {
        let sql = "SELECT a FROM t WHERE s = ? AND n IN (?, ?) AND LOCATE(LOWER(?), b) > 0";
        let params = Params::Positional(vec!["it's".into(), 1_i64.into(), Value::NULL, "a\\b".into()]);
        assert_eq!(
            inline_values(sql, params),
            "SELECT a FROM t WHERE s = 'it\\'s' AND n IN (1, NULL) AND LOCATE(LOWER('a\\\\b'), b) > 0"
        );
        assert_eq!(inline_values("SELECT 1", Params::Empty), "SELECT 1");
        // A `?` with no value left stays.
        assert_eq!(inline_values("SELECT ?, ?", Params::Positional(vec![7_i64.into()])), "SELECT 7, ?");
    }
}
