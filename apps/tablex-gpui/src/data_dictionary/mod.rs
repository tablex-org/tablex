//! Data dictionary: the documentation of a schema (or database, or MongoDB database) as one file a person can read, share or commit.
//!
//! * `model`: the objects, columns, keys, foreign keys and indexes the file says, built by the app from what the driver describes
//!   (no GPUI, no driver), and the headings of the file (in the language of the app);
//! * `markdown` and `html`: the two formats, each writing a whole [`Dictionary`] as text.
//!
//! Nothing here knows a connection: no host, port or user name is ever part of a [`Dictionary`], so none can reach the file.

mod build;
mod html;
mod markdown;
mod model;

pub use build::{collection_from, object_from, CatalogNote, Include};
pub use model::{DictColumn, DictForeignKey, DictIndex, DictKey, DictObject, Dictionary, Format, KeyKind, Labels, ObjectKind};

#[cfg(test)]
mod tests;
