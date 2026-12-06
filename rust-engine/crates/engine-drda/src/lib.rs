//! Pure-Rust DRDA client (the Db2 wire protocol), blocking, no IBM client libraries.
//!
//! Everything runs on the calling thread. A [`Connection`] negotiates the protocol (EXCSAT: manager
//! levels, UTF-8 CCSID 1208), authenticates with user id and password (encrypted with AES-256 unless TLS
//! carries them, see [`Security`]) and
//! opens the database (ACCRDB). Statements run in the CLI default packages every Db2 LUW database has
//! (`NULLID.SYSSH200`). The client never commits by itself: call [`Connection::commit`].
//!
//! ```no_run
//! use engine_drda::{Config, Connection};
//!
//! let mut conn = Connection::connect(&Config::new("db2.example.com", 50000, "SAMPLE", "user", "password"))?;
//! conn.execute("insert into t values (1, 'a')")?;
//! let mut cursor = conn.query("select id, name from t")?;
//! while cursor.fetch(|row| println!("{} {}", row[0], row[1]))? {}
//! drop(cursor);
//! conn.commit()?;
//! # Ok::<(), engine_drda::Error>(())
//! ```
//!
//! Statements with parameter markers take [`Param`] values: [`Connection::execute_with`] and
//! [`Connection::query_with`] for one run, [`Connection::prepare`] for a [`Statement`] that runs many times.
//!
//! ```no_run
//! use engine_drda::{Config, Connection, Param};
//!
//! let mut conn = Connection::connect(&Config::new("db2.example.com", 50000, "SAMPLE", "user", "password"))?;
//! let mut insert = conn.prepare("insert into t values (?, ?)")?;
//! for (id, name) in [(1, "a"), (2, "b")] {
//!     insert.execute(&[Param::Int(id), Param::Text(name)])?;
//! }
//! drop(insert);
//! conn.commit()?;
//! # Ok::<(), engine_drda::Error>(())
//! ```
//!
//! A running statement can be cancelled from another thread with a [`Canceller`] (an interrupt request
//! on a second connection): the statement fails with `Error::Cancelled` and the session carries on. As
//! a last resort the flag of [`Connection::interrupt_flag`] ends the wait with `Error::Interrupted`; the
//! connection is then unusable.

mod auth;
mod cancel;
mod conn;
mod ddm;
mod dss;
mod error;
mod fdoca;
mod params;
mod query;
mod reader;
mod row;
mod sqlca;
mod statement;
mod transport;
mod value;

#[cfg(test)]
mod testkit;
#[cfg(test)]
mod trace;

pub use cancel::Canceller;
pub use conn::{Authentication, Connection, ServerInfo};
pub use params::Param;
pub use statement::Statement;
pub use query::{Column, Cursor, SqlType};
pub use value::{Date, DecFloat, DecFloatKind, Decimal, Time, Timestamp, Value};
pub use error::{AuthError, Error, ReplyError, Result, SqlError};
pub use transport::{Config, Security, TlsConfig};
