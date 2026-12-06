//! Pure-Rust DRDA client (the Db2 wire protocol), blocking, no IBM client libraries.
//!
//! Everything runs on the calling thread. A [`Connection`] negotiates the protocol (EXCSAT: manager
//! levels, UTF-8 CCSID 1208), authenticates with user id and password (SECMEC 3; use TLS for it) and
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
//! A long wait for the server can be ended from another thread: set the flag of
//! [`Connection::interrupt_flag`]; the call fails with `Error::Interrupted` and the connection is then
//! unusable (a cancel that keeps the session is future work).

mod conn;
mod ddm;
mod dss;
mod error;
mod fdoca;
mod query;
mod reader;
mod row;
mod sqlca;
mod transport;
mod value;

#[cfg(test)]
mod trace;

pub use conn::{Connection, ServerInfo};
pub use query::{Column, Cursor, SqlType};
pub use value::{Date, DecFloat, DecFloatKind, Decimal, Time, Timestamp, Value};
pub use error::{AuthError, Error, ReplyError, Result, SqlError};
pub use transport::{Config, TlsConfig};
