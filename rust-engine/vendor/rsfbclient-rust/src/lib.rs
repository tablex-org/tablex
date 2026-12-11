//! Firebird client implementation in pure rust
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
    clippy::chunks_exact_to_as_chunks,
    clippy::manual_repeat_n,
    clippy::drain_collect,
    clippy::unnecessary_literal_unwrap,
    clippy::type_complexity,
    clippy::new_without_default,
    clippy::large_enum_variant
)]

mod blr;
mod client;
mod consts;
mod events;
mod raw;
mod srp;
mod status_map;
mod util;
mod wire;
mod wirecrypt;
mod xsqlda;

pub use client::{
    DbHandle, RustFbClient, RustFbClientAttachmentConfig, StmtHandle, TrHandle, WireCrypt,
};
pub use raw::RawValue;

#[cfg(feature = "fuzz_testing")]
pub use self::{blr::*, wire::*, xsqlda::*};
