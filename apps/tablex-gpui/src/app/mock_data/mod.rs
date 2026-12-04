//! Generate Test Data: the navigator's "Generate Test Data…" opens a tab that fills a table with made-up rows. Each column gets a
//! generator (inferred from its type and name, changeable), the first rows show in the app's result grid, and the INSERT of the first
//! batch is reviewed before the rows go in, in batches through the import's own load (`data_import::run`) on a session of its own.
//!
//! * `infer`: the generator a column starts with and the ones it may be given;
//! * `source`: the generated rows as the load's row source, the INSERT of the review, the reads of parent keys and enum labels;
//! * `mongo`: a MongoDB collection as the table: its fields from a sample, and the writer that inserts the documents;
//! * `view`, `panels`: the wizard of the tab;
//! * `tab`: opening the tab, the gates, the worker thread and what follows a run.
//!
//! The generators themselves (values, seeds, unique keys, foreign keys) are `crate::mock_data`, which knows nothing of the app.

mod infer;
mod mongo;
mod panels;
mod source;
mod tab;
pub(in crate::app) mod view;

pub(in crate::app) use tab::MockViews;
