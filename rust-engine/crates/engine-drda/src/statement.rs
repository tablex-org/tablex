//! Statements with parameters: one-shot (`execute_with`) and prepared for repeated use (`Statement`).

use crate::conn::{Connection, Reply, SECTION};
use crate::ddm::{cp, put, put_bytes};
use crate::dss::{DssType, RequestChain};
use crate::error::{protocol, Error, Result};
use crate::params::{self, Param};
use crate::query::{bind_all, read_sqldard, Cursor, Described};

/// TYPSQLDA of DSCSQLSTT: the standard SQLDA of the input variables.
const STANDARD_INPUT: u8 = 1;

impl Connection {
    /// Runs a statement with parameter markers (`?`) that returns no rows and returns the number of
    /// rows it affected. `params` are the values in marker order. The unit of work stays open.
    pub fn execute_with(&mut self, sql: &str, params: &[Param<'_>]) -> Result<u64> {
        self.ready()?;
        if params.iter().any(|p| matches!(p, Param::Null)) {
            // a NULL takes its type from the marker it goes to: ask the server first
            return self.prepare(sql)?.execute(params);
        }
        let bound = bind_all(params, self.le, &[])?;
        let mut chain = RequestChain::new();
        let corr = self.next_correlator();
        let mut p = Vec::new();
        put(&mut p, cp::PRPSQLSTT, |b| put_bytes(b, cp::PKGNAMCSN, &self.pkgnamcsn(SECTION)));
        chain.push(DssType::Request, corr, &p);
        chain.push(DssType::Object, corr, &self.sqlstt(sql));
        self.push_exec(&mut chain, SECTION, bound.as_ref());
        self.send(&chain)?;
        let reply = self.read_reply()?;
        let ca = self.check(&reply)?;
        Ok(ca.map(|c| c.sqlerrd[2].max(0) as u64).unwrap_or(0))
    }

    /// Prepares a statement to run many times with different parameters. The statement stays prepared
    /// across commits and rollbacks until it is dropped; the connection is used through it meanwhile.
    pub fn prepare(&mut self, sql: &str) -> Result<Statement<'_>> {
        self.ready()?;
        let mut chain = RequestChain::new();
        let corr = self.next_correlator();
        let mut p = Vec::new();
        put(&mut p, cp::PRPSQLSTT, |b| {
            put_bytes(b, cp::PKGNAMCSN, &self.pkgnamcsn(SECTION));
            put_bytes(b, cp::RTNSQLDA, &[0xF1]);
        });
        chain.push(DssType::Request, corr, &p);
        chain.push(DssType::Object, corr, &self.sqlstt(sql));
        let corr = self.next_correlator();
        let mut p = Vec::new();
        put(&mut p, cp::DSCSQLSTT, |b| {
            put_bytes(b, cp::PKGNAMCSN, &self.pkgnamcsn(SECTION));
            put_bytes(b, cp::TYPSQLDA, &[STANDARD_INPUT]);
        });
        chain.push(DssType::Request, corr, &p);
        self.send(&chain)?;
        let reply = self.read_reply()?;
        // the prepare's SQLDARD (the columns), then the input description (the markers)
        let mut dards = Vec::new();
        for obj in reply.objects() {
            let obj = obj.map_err(|e| self.fail(e))?;
            if obj.codepoint == cp::SQLDARD {
                dards.push(read_sqldard(obj.data, self.le)?);
            }
        }
        self.check(&reply)?;
        // a statement without result columns gets an SQLCARD from the prepare, not an SQLDARD
        let (columns, markers) = match <[Vec<Described>; 1]>::try_from(dards) {
            Ok([markers]) => (Vec::new(), markers),
            Err(dards) => match <[Vec<Described>; 2]>::try_from(dards) {
                Ok([columns, markers]) => (columns, markers),
                Err(_) => return Err(protocol("the server did not describe the prepared statement")),
            },
        };
        let binary = markers.iter().map(is_binary).collect();
        Ok(Statement { conn: self, columns, binary })
    }
}

/// A prepared statement. Holds the connection until dropped; it survives `commit` and `rollback` (use them
/// through the statement), so a long batch can commit in steps.
pub struct Statement<'c> {
    conn: &'c mut Connection,
    columns: Vec<Described>,
    /// For each parameter marker: it is of a binary type.
    binary: Vec<bool>,
}

/// BINARY, VARBINARY, BLOB and the character types FOR BIT DATA (CCSID 0).
fn is_binary(d: &Described) -> bool {
    match d.sqltype & !1 {
        908 | 912 | 404 => true,
        448 | 452 | 456 | 408 => d.ccsid == 0,
        _ => false,
    }
}

impl<'c> Statement<'c> {
    /// The number of parameter markers in the statement.
    pub fn param_count(&self) -> usize {
        self.binary.len()
    }

    /// True when the statement returns rows (use [`Statement::query`]).
    pub fn returns_rows(&self) -> bool {
        !self.columns.is_empty()
    }

    fn bind(&self, params: &[Param<'_>]) -> Result<Option<params::Bound>> {
        if params.len() != self.binary.len() {
            return Err(Error::Param(format!("the statement has {} parameter markers, {} values were given", self.binary.len(), params.len())));
        }
        bind_all(params, self.conn.le, &self.binary)
    }

    /// Runs the statement and returns the number of rows it affected.
    pub fn execute(&mut self, params: &[Param<'_>]) -> Result<u64> {
        self.conn.ready()?;
        let bound = self.bind(params)?;
        self.conn.exec_prepared(SECTION, bound.as_ref())
    }

    /// Commits the unit of work. The statement stays prepared.
    pub fn commit(&mut self) -> Result<()> {
        self.conn.commit()
    }

    /// Rolls the unit of work back. The statement stays prepared.
    pub fn rollback(&mut self) -> Result<()> {
        self.conn.rollback()
    }

    /// Runs the statement once for each row of `rows` and returns the rows affected in all. Stops at
    /// the first error (the rows before it stay applied in the open unit of work).
    pub fn execute_batch<'p, R>(&mut self, rows: impl IntoIterator<Item = R>) -> Result<u64>
    where
        R: AsRef<[Param<'p>]>,
    {
        let mut total = 0;
        for row in rows {
            total += self.execute(row.as_ref())?;
        }
        Ok(total)
    }

    /// Opens a cursor on the statement.
    pub fn query(&mut self, params: &[Param<'_>]) -> Result<Cursor<'_>> {
        let reply = self.open_reply(params)?;
        self.conn.open_cursor(reply, self.columns.clone())
    }

    /// `query` that hands the connection to the cursor (the statement ends with the call).
    pub(crate) fn into_query(mut self, params: &[Param<'_>]) -> Result<Cursor<'c>> {
        if self.columns.is_empty() {
            // not a query: run it, the cursor carries the rows it changed
            let affected = self.execute(params)?;
            return Ok(self.conn.finished_cursor(affected));
        }
        let reply = self.open_reply(params)?;
        let Statement { conn, columns, .. } = self;
        conn.open_cursor(reply, columns)
    }

    /// Sends the OPNQRY with the parameters and reads the reply.
    fn open_reply(&mut self, params: &[Param<'_>]) -> Result<Reply> {
        self.conn.ready()?;
        if self.columns.is_empty() {
            return Err(Error::Param("the statement returns no rows: use execute".into()));
        }
        let bound = self.bind(params)?;
        let mut chain = RequestChain::new();
        self.conn.push_open(&mut chain, SECTION, bound.as_ref());
        self.conn.send(&chain)?;
        self.conn.read_reply()
    }
}
