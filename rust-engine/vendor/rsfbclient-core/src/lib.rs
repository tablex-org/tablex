//! Types, traits and constants to abstract over the different
//! implementations of the firebird client
// Upstream's style, kept as it is so the copy stays easy to compare with the original: these lints
// (and the chrono 0.4 calls that are deprecated now) are not worth a rewrite of code that is not ours.
#![allow(
    deprecated,
    dead_code,
    unused_imports,
    unexpected_cfgs,
    mismatched_lifetime_syntaxes,
    clippy::manual_is_multiple_of,
    clippy::needless_borrows_for_generic_args,
    clippy::derivable_impls,
    clippy::too_many_arguments,
    clippy::needless_return,
    clippy::manual_div_ceil,
    clippy::manual_map,
    clippy::unnecessary_cast,
    clippy::manual_slice_size_calculation,
    clippy::manual_repeat_n,
    clippy::drain_collect,
    clippy::unnecessary_literal_unwrap,
    clippy::type_complexity,
    clippy::new_without_default,
    clippy::large_enum_variant
)]

mod array;
pub mod charset;
mod connection;
pub mod date_time;
mod decimal;
pub(crate) mod error;
pub mod ibase;
mod params;
mod row;
mod sql_params;
mod statement_info;
mod transaction;

pub use array::*;
pub use charset::Charset;
pub use connection::*;
pub use error::{ExternalPsqlContext, FbError, SqlDiagnostics};
pub use params::*;
pub use row::*;
pub use statement_info::*;
pub use transaction::*;

pub use decimal::FixedDecimal;

#[derive(Debug, Clone)]
/// Sql parameter / column data
pub enum SqlType {
    /// Identifier of an ARRAY in the transaction that returned or created it.
    Array(ArrayId),

    Text(String),

    /// Bind UTF-8 text as a text BLOB. Result columns still use [`Self::Text`].
    TextBlob(String),

    Integer(i64),

    /// Firebird 4+ `INT128` value.
    Int128(i128),

    Floating(f64),

    /// Fixed-point NUMERIC/DECIMAL without a floating-point conversion.
    Decimal(FixedDecimal),

    Timestamp(chrono::NaiveDateTime),

    /// A `TIME` column: a time of day, no date. Result columns only; a parameter of this type
    /// is sent as a timestamp on 1970-01-01, which the server cuts down to the time.
    Time(chrono::NaiveTime),

    Binary(Vec<u8>),

    /// Bytes in a fixed or varying character string with charset OCTETS.
    /// This is distinct from a binary BLOB.
    Octets(Vec<u8>),

    /// Only works in fb >= 3.0
    Boolean(bool),

    Null,
}

impl SqlType {
    /// Returns `true` if the type is `NULL`
    pub fn is_null(&self) -> bool {
        matches!(self, Null)
    }
}
