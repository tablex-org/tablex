//!
//! Rust Firebird Client
//!
//! Preparation and execution of statements
//!

use crate::{
    transaction::{Transaction, TransactionData},
    Connection,
};
use rsfbclient_core::{
    Column, FbError, FirebirdClient, FreeStmtOp, FromRow, IntoParams, NamedParams, StmtType,
};

pub struct Statement<'c, 't, C: FirebirdClient> {
    pub(crate) data: StatementData<C>,
    pub(crate) tr: &'t mut Transaction<'c, C>,
}

impl<'c, 't, C> Statement<'c, 't, C>
where
    C: FirebirdClient,
{
    /// Prepare the statement that will be executed
    pub fn prepare(
        tr: &'t mut Transaction<'c, C>,
        sql: &str,
        named_params: bool,
    ) -> Result<Self, FbError> {
        let data = StatementData::prepare(tr.conn, &mut tr.data, sql, named_params)?;

        Ok(Statement { data, tr })
    }

    /// The server's classification of this prepared statement.
    pub fn statement_type(&self) -> StmtType {
        self.data.stmt_type
    }

    /// Read input and output metadata without executing this statement.
    pub fn describe(&mut self) -> Result<rsfbclient_core::StatementDescription, FbError> {
        let (parameters, columns) = self
            .tr
            .conn
            .cli
            .statement_descriptors(&mut self.data.handle)?;
        Ok(rsfbclient_core::StatementDescription {
            statement_type: self.data.stmt_type,
            parameters,
            columns,
        })
    }

    /// `isc_dsql_sql_info` on this prepared statement: asks for `items` and returns the reply
    /// as the server wrote it.
    pub fn info_sql(&mut self, items: &[u8]) -> Result<Vec<u8>, FbError> {
        self.tr.conn.cli.info_sql(&mut self.data.handle, items)
    }

    /// The plan the server made for this prepared statement: the legacy plan and, on Firebird 3
    /// and later, the explained plan, as text in `charset` (the connection's). Nothing is executed.
    pub fn plan(
        &mut self,
        charset: &rsfbclient_core::Charset,
    ) -> Result<rsfbclient_core::StatementPlan, FbError> {
        rsfbclient_core::read_statement_plan(charset, |items| self.info_sql(items))
    }

    /// Execute the current statement, returning a
    /// count of affected rows upon success
    ///
    /// Use `()` for no parameters or a tuple of parameters
    pub fn execute<T>(&mut self, params: T) -> Result<usize, FbError>
    where
        T: IntoParams,
    {
        self.data.execute(self.tr.conn, &mut self.tr.data, params)
    }

    /// Execute the current statement
    /// and returns the lines founds
    ///
    /// Use `()` for no parameters or a tuple of parameters
    pub fn query<'s, R, P>(&'s mut self, params: P) -> Result<StatementFetch<'c, 's, R, C>, FbError>
    where
        R: FromRow,
        P: IntoParams,
    {
        self.data.query(self.tr.conn, &mut self.tr.data, params)?;

        Ok(StatementFetch {
            stmt: &mut self.data,
            tr: self.tr,
            _marker: Default::default(),
        })
    }
}

impl<C> Drop for Statement<'_, '_, C>
where
    C: FirebirdClient,
{
    fn drop(&mut self) {
        self.data.close(self.tr.conn).ok();
    }
}
/// Cursor to fetch the results of a statement
pub struct StatementFetch<'c, 's, R, C: FirebirdClient> {
    pub(crate) stmt: &'s mut StatementData<C>,
    /// Transaction needs to be alive for the fetch to work
    pub(crate) tr: &'s mut Transaction<'c, C>,
    /// Type to convert the rows
    _marker: std::marker::PhantomData<R>,
}

impl<'c, 's, R, C> StatementFetch<'c, 's, R, C>
where
    R: FromRow,
    C: FirebirdClient,
{
    /// Fetch for the next row
    pub fn fetch(&mut self) -> Result<Option<R>, FbError> {
        self.stmt
            .fetch(self.tr.conn, &mut self.tr.data)
            .and_then(|row| row.map(FromRow::try_from).transpose())
    }
}

impl<T, C> Iterator for StatementFetch<'_, '_, T, C>
where
    T: FromRow,
    C: FirebirdClient,
{
    type Item = Result<T, FbError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.fetch().transpose()
    }
}

impl<R, C> Drop for StatementFetch<'_, '_, R, C>
where
    C: FirebirdClient,
{
    fn drop(&mut self) {
        self.stmt.close_cursor(self.tr.conn).ok();
    }
}

/// Low level statement handler.
///
/// Needs to be closed calling `close` before dropping.
pub struct StatementData<C: FirebirdClient> {
    pub(crate) handle: C::StmtHandle,
    pub(crate) stmt_type: StmtType,
    named_params: NamedParams,
}

impl<C: FirebirdClient> StatementData<C>
where
    C::StmtHandle: Send,
{
    /// Prepare the statement that will be executed
    pub fn prepare(
        conn: &mut Connection<C>,
        tr: &mut TransactionData<C>,
        raw_sql: &str,
        named_params: bool,
    ) -> Result<Self, FbError> {
        let named_params = if named_params {
            NamedParams::parse(raw_sql)?
        } else {
            NamedParams::empty(raw_sql)
        };
        let sql = &named_params.sql;

        let start = conn.last_prepare_time.map(|_| std::time::Instant::now());
        let prepared =
            conn.cli
                .prepare_statement(&mut conn.handle, &mut tr.handle, conn.dialect, sql);
        if let Some(start) = start {
            conn.last_prepare_time = Some(start.elapsed());
        }
        let (stmt_type, handle) = prepared?;

        Ok(Self {
            stmt_type,
            handle,
            named_params,
        })
    }

    /// Execute the current statement without returnig any row
    ///
    /// Use `()` for no parameters or a tuple of parameters
    pub fn execute<T>(
        &mut self,
        conn: &mut Connection<C>,
        tr: &mut TransactionData<C>,
        params: T,
    ) -> Result<usize, FbError>
    where
        T: IntoParams,
    {
        let rows_count = conn.cli.execute(
            &mut conn.handle,
            &mut tr.handle,
            &mut self.handle,
            self.named_params.convert(params)?,
        )?;

        if self.stmt_type == StmtType::Select {
            // Close the cursor, as it will not be used
            self.close_cursor(conn)?;
        }

        Ok(rows_count)
    }

    /// Execute the current statement with input and returns a single row
    ///
    /// Use `()` for no parameters or a tuple of parameters
    pub fn execute2<T>(
        &mut self,
        conn: &mut Connection<C>,
        tr: &mut TransactionData<C>,
        params: T,
    ) -> Result<Vec<Column>, FbError>
    where
        T: IntoParams,
    {
        conn.cli.execute2(
            &mut conn.handle,
            &mut tr.handle,
            &mut self.handle,
            self.named_params.convert(params)?,
        )
    }

    /// Open the current statement's result cursor.
    ///
    /// Use `()` for no parameters or a tuple of parameters
    pub fn query<'s, T>(
        &'s mut self,
        conn: &'s mut Connection<C>,
        tr: &mut TransactionData<C>,
        params: T,
    ) -> Result<(), FbError>
    where
        T: IntoParams,
    {
        conn.cli.execute_cursor(
            &mut conn.handle,
            &mut tr.handle,
            &mut self.handle,
            self.named_params.convert(params)?,
        )
    }

    /// Fetch for the next row, needs to be called after `query`
    pub fn fetch(
        &mut self,
        conn: &mut Connection<C>,
        tr: &mut TransactionData<C>,
    ) -> Result<Option<Vec<Column>>, FbError> {
        conn.cli
            .fetch(&mut conn.handle, &mut tr.handle, &mut self.handle)
    }

    /// Passes over up to `count` rows of the executed cursor without reading their blobs.
    pub fn skip(
        &mut self,
        conn: &mut Connection<C>,
        tr: &mut TransactionData<C>,
        count: u64,
    ) -> Result<u64, FbError> {
        conn.cli
            .skip_rows(&mut conn.handle, &mut tr.handle, &mut self.handle, count)
    }

    /// Closes the statement cursor, if it was open
    pub fn close_cursor(&mut self, conn: &mut Connection<C>) -> Result<(), FbError> {
        conn.cli.free_statement(&mut self.handle, FreeStmtOp::Close)
    }

    /// Closes the statement
    pub fn close(&mut self, conn: &mut Connection<C>) -> Result<(), FbError> {
        conn.cli.free_statement(&mut self.handle, FreeStmtOp::Drop)
    }
}
