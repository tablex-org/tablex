//! Test data: the values and rows the "Generate Test Data" tab inserts into a table. Pure logic, no GPUI and no driver.
//!
//! * `rng`: SplitMix64, one stream per column, so a seed gives the same rows on every OS and version;
//! * `words`: the small built-in word lists (names, cities, lorem; emails use the RFC 2606 domains);
//! * `generators`: what each generator makes from its parameter text, within the limits of the column's type;
//! * `mongo`: a generated cell as the BSON value of a MongoDB field, a row as a document;
//! * `rows`: whole rows with foreign keys (a tuple of the parent's keys) and unique keys (repeats dropped).

pub mod generators;
pub mod mongo;
pub mod rng;
pub mod rows;
mod words;
