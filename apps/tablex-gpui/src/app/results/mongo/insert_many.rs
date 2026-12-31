//! Documents of a MongoDB result as an `insertMany` for mongosh: what SQL INSERT is to a table, for Copy and Export.
//!
//! The values come from the page the driver holds, not from the text of the cells, so an Int64, a Decimal128 or a date is
//! written as one. Reading them can be slow on a large page: it runs in the background.

use super::super::super::*;
use super::super::copy::CopyOutput;
use crate::grid::CellRange;
use engine_driver_host::SharedDriverSession;
use serde_json::{Map, Value};
use std::collections::HashSet;

/// Where one document is read from.
enum Source {
    Read(Map<String, Value>),
    Held { page: u64, row: u64 },
}

/// The staged changes of a document, field by field (`None`: removed).
type StagedFields = Vec<(String, Option<Value>)>;

/// The documents to write; [`Self::script`] reads them (blocking).
pub(in crate::app) struct InsertMany {
    collection: String,
    session: Option<Arc<SharedDriverSession>>,
    documents: Vec<(Source, StagedFields)>,
    /// The fields of the picked columns.
    fields: HashSet<String>,
}

impl InsertMany {
    pub(in crate::app) fn len(&self) -> usize {
        self.documents.len()
    }

    pub(in crate::app) fn script(self) -> Result<String, String> {
        let Self { collection, session, documents, fields } = self;
        let mut written = Vec::with_capacity(documents.len());
        for (source, staged) in documents {
            let mut document = match source {
                Source::Read(document) => document,
                Source::Held { page, row } => {
                    let session = session.as_ref().ok_or("Driver session is not connected")?;
                    let held = session.inspect_row(page, row).map_err(|error| error.to_string())?;
                    super::super::undo_saved::document_of_fields(held.fields)
                }
            };
            document.retain(|name, _| fields.contains(name));
            for (name, value) in staged {
                match value {
                    Some(value) => document.insert(name, value),
                    None => document.shift_remove(&name),
                };
            }
            written.push(document);
        }
        insert_many(&collection, written)
    }
}

/// `db.getCollection("…").insertMany([…])` with one document a line, in shell syntax.
fn insert_many(collection: &str, documents: Vec<Map<String, Value>>) -> Result<String, String> {
    let documents = documents
        .into_iter()
        .map(|document| crate::cell_value::shell_text(&Value::Object(document), false).map(|text| format!("  {text}")).ok_or("A document cannot be written in shell syntax"))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(format!("db.getCollection({}).insertMany([\n{}\n]);\n", Value::from(collection), documents.join(",\n")))
}

impl AppRoot {
    /// The result holds documents of a collection: they can be written as an `insertMany`.
    pub(in crate::app) fn insert_many_offered(&self, tab_id: u64) -> bool {
        self.workspace.tab(tab_id).is_some_and(|tab| tab.query_mode.is_mongo_find() && !tab.collection.is_empty())
    }

    /// The documents of `blocks` (they share their rows) with the fields of their columns.
    pub(in crate::app) fn insert_many_of(&self, tab_id: u64, blocks: &[CellRange]) -> Result<InsertMany, String> {
        let tab = self.workspace.tab(tab_id).filter(|_| self.insert_many_offered(tab_id)).ok_or("These rows are no documents of a collection")?;
        let runtime = self.workspace.runtime(tab_id).ok_or("No active result tab")?;
        let first = blocks.first().ok_or("Select cells first")?.normalized();
        if first.end.row >= runtime.grid.row_count() {
            return Err("Selected cells are outside the current page".into());
        }
        let fields: HashSet<String> = blocks
            .iter()
            .flat_map(|block| block.normalized().start.column..=block.normalized().end.column)
            .filter_map(|column| runtime.grid.column_name(self.source_column_for_display(tab_id, column)?).map(str::to_owned))
            .collect();
        let fixture = self.scenario_ui.service.is_some();
        let documents = (first.start.row..=first.end.row)
            .map(|row| {
                let held = runtime.grid.source_row(row) as u64;
                let source = if fixture {
                    Source::Read(super::super::undo_saved::document_of_fields(self.mongo_row_fields(tab_id, row)?.fields.clone()))
                } else {
                    let (page, row) = runtime.driver_page_of_row(held).ok_or("Mongo result page is unavailable")?;
                    Source::Held { page, row }
                };
                let staged = fields
                    .iter()
                    .filter_map(|field| match runtime.mongo.mutations.latest_field_change(row, field)? {
                        crate::mongo_result::PendingMongoMutation::Update { value, .. } => Some((field.clone(), Some(value.clone()))),
                        _ => Some((field.clone(), None)),
                    })
                    .collect();
                Ok::<_, String>((source, staged))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(InsertMany { collection: tab.collection.clone(), session: self.driver_runtime.sessions.get(&tab.connection_id).cloned(), documents, fields })
    }

    /// Copy As insertMany: the selected cells.
    pub(in crate::app) fn copy_insert_many(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let documents = match self.insert_many_of(tab_id, &self.selection_blocks(tab_id)) {
            Ok(documents) => documents,
            Err(error) => return self.finish_copy(tab_id, Err(error), cx),
        };
        let work = cx.background_executor().spawn(smol::unblock(move || documents.script()));
        cx.spawn(async move |this, cx| {
            let written = work.await.and_then(|text| {
                if text.len() > super::super::copy::COPY_MAX_BYTES {
                    return Err("Formatted copy exceeds 16 MiB".into());
                }
                Ok(CopyOutput { text, notice: None })
            });
            let _ = this.update(cx, |this, cx| this.finish_copy(tab_id, written, cx));
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn documents_are_written_with_their_types_one_a_line() {
        let row = |value: Value| value.as_object().unwrap().clone();
        let text = insert_many(
            "or\"ders",
            vec![
                row(json!({"_id": {"$oid": "507f1f77bcf86cd799439011"}, "n": {"$numberLong": "5"}, "at": {"$date": {"$numberLong": "0"}}, "a b": null})),
                row(json!({"note": "it's", "in": {"x": [1, {"$numberDecimal": "1.50"}]}})),
            ],
        )
        .unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4, "{text}");
        assert_eq!((lines[0], lines[3]), (r#"db.getCollection("or\"ders").insertMany(["#, "]);"));
        for part in ["ObjectId(", "Long(", "ISODate(", "null"] {
            assert!(lines[1].contains(part), "{part}: {text}");
        }
        assert!(lines[1].ends_with(',') && lines[2].contains("Decimal128("), "{text}");
        assert!(engine_mongo_script::shell_value::parse_value(lines[2].trim(), engine_mongo_script::shell_value::NumberTyping::Mongosh).is_ok(), "{text}");
    }
}
