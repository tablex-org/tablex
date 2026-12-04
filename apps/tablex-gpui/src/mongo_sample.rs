//! What a MongoDB collection looks like, from a sample of its documents: every field path, the BSON types found under it and how many of
//! the documents have it. A collection has no schema to read, so the data dictionary (and the test data generator) learn one from
//! `$sample`.
//!
//! * [`sample_request`]: the request that draws the sample (the `mongo_aggregate` query every driver with aggregation answers);
//! * [`Sampler`]: walks the documents (nested documents as `a.b`, arrays as `tags[]`, down to [`MAX_DEPTH`] levels) and keeps one
//!   counter per path;
//! * [`document_of`]: a row the driver inspects (canonical Extended JSON per field) back as a document.
//!
//! No GPUI and no driver here: the pages come from the caller.

use std::collections::{BTreeMap, HashMap, HashSet};

use bson::{Bson, Document};
use engine_driver_api::{OperationId, QueryRequest};

/// Documents a sample holds unless the user says otherwise.
pub const DEFAULT_SIZE: u32 = 100;
/// The most documents a sample is allowed to hold.
pub const MAX_SIZE: u32 = 1000;
/// Levels of nesting a path may have: `a.b.c.d` is four. Deeper fields are summarised by the type of the field at the limit.
pub const MAX_DEPTH: usize = 4;
/// Documents one page of the sample holds (the driver pages an aggregation at 200).
pub const PAGE: u32 = 200;

/// A sample size the user typed, kept in `1..=MAX_SIZE`.
pub fn clamp_size(size: u32) -> u32 {
    size.clamp(1, MAX_SIZE)
}

/// The page of a `$sample` of `size` documents of `collection` that starts at `offset`.
pub fn sample_request(operation_id: OperationId, database: &str, collection: &str, size: u32, offset: u64) -> QueryRequest {
    QueryRequest {
        kind: "mongo_aggregate".into(),
        operation_id,
        database: Some(database.into()),
        object: Some(collection.into()),
        offset,
        limit: u64::from(PAGE.min(clamp_size(size))),
        payload: serde_json::json!({ "pipeline": [{ "$sample": { "size": clamp_size(size) } }], "mode": "full" }),
    }
}

/// The document of an inspected row: its fields, each the canonical Extended JSON the driver gives, in order. A value that is not
/// valid Extended JSON stays what JSON says it is.
pub fn document_of<'a>(fields: impl IntoIterator<Item = (&'a str, &'a serde_json::Value)>) -> Document {
    let mut document = Document::new();
    for (name, value) in fields {
        let value = Bson::try_from(value.clone()).unwrap_or(Bson::Null);
        document.insert(name, value);
    }
    document
}

/// The name of a BSON type as `mongosh` and the server's `$type` say it.
pub fn type_name(value: &Bson) -> &'static str {
    match value {
        Bson::Double(_) => "double",
        Bson::String(_) => "string",
        Bson::Array(_) => "array",
        Bson::Document(_) => "object",
        Bson::Boolean(_) => "bool",
        Bson::Null => "null",
        Bson::RegularExpression(_) => "regex",
        Bson::JavaScriptCode(_) => "javascript",
        Bson::JavaScriptCodeWithScope(_) => "javascriptWithScope",
        Bson::Int32(_) => "int",
        Bson::Int64(_) => "long",
        Bson::Timestamp(_) => "timestamp",
        Bson::Binary(_) => "binData",
        Bson::ObjectId(_) => "objectId",
        Bson::DateTime(_) => "date",
        Bson::Symbol(_) => "symbol",
        Bson::Decimal128(_) => "decimal",
        Bson::Undefined => "undefined",
        Bson::MaxKey => "maxKey",
        Bson::MinKey => "minKey",
        Bson::DbPointer(_) => "dbPointer",
    }
}

/// One field path of a sample.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampledField {
    /// `address.city`, `tags[]`, `items[].sku`.
    pub path: String,
    /// The types found, the most common first (a field that is an `int` in some documents and a `double` in others lists both).
    pub types: Vec<&'static str>,
    /// Of the documents of the sample, how many have the field: `1..=100`.
    pub percent: u8,
}

/// The fields of a sample, in the order they were first met (`_id` first, as the server puts it).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sample {
    pub documents: usize,
    pub fields: Vec<SampledField>,
}

#[derive(Default)]
struct Counter {
    present: usize,
    types: BTreeMap<&'static str, usize>,
}

/// Reads the documents of a sample one at a time.
#[derive(Default)]
pub struct Sampler {
    documents: usize,
    index: HashMap<String, usize>,
    paths: Vec<(String, Counter)>,
    /// The `_id`s of the documents counted by [`Sampler::add_unique`].
    ids: HashSet<String>,
}

impl Sampler {
    pub fn new() -> Self {
        Self::default()
    }

    /// [`Sampler::add`] for a document whose `_id` was not counted before: the pages of a `$sample` the driver re-draws can hand the same
    /// document twice. A document without `_id` is always counted. `false`: it was a repeat.
    pub fn add_unique(&mut self, document: &Document) -> bool {
        if let Some(id) = document.get("_id") {
            if !self.ids.insert(format!("{id:?}")) {
                return false;
            }
        }
        self.add(document);
        true
    }

    /// Counts one document: a path counts once for it however many times an array repeats it.
    pub fn add(&mut self, document: &Document) {
        self.documents += 1;
        let mut met: Vec<(String, &'static str)> = Vec::new();
        for (name, value) in document {
            Self::walk(name.clone(), value, 1, &mut met);
        }
        let (mut pairs, mut paths) = (HashSet::new(), HashSet::new());
        for (path, kind) in met {
            if !pairs.insert((path.clone(), kind)) {
                continue;
            }
            let at = match self.index.get(&path) {
                Some(&at) => at,
                None => {
                    self.paths.push((path.clone(), Counter::default()));
                    self.index.insert(path.clone(), self.paths.len() - 1);
                    self.paths.len() - 1
                }
            };
            let counter = &mut self.paths[at].1;
            *counter.types.entry(kind).or_default() += 1;
            if paths.insert(path) {
                counter.present += 1;
            }
        }
    }

    fn walk(path: String, value: &Bson, depth: usize, met: &mut Vec<(String, &'static str)>) {
        met.push((path.clone(), type_name(value)));
        if depth >= MAX_DEPTH {
            return;
        }
        match value {
            Bson::Document(inner) => {
                for (name, value) in inner {
                    Self::walk(format!("{path}.{name}"), value, depth + 1, met);
                }
            }
            Bson::Array(items) => {
                for item in items {
                    Self::walk(format!("{path}[]"), item, depth + 1, met);
                }
            }
            _ => {}
        }
    }

    pub fn finish(self) -> Sample {
        let documents = self.documents;
        let fields = self
            .paths
            .into_iter()
            .map(|(path, counter)| {
                let mut types: Vec<(&'static str, usize)> = counter.types.into_iter().collect();
                types.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
                SampledField { path, types: types.into_iter().map(|(name, _)| name).collect(), percent: percent(counter.present, documents) }
            })
            .collect();
        Sample { documents, fields }
    }
}

/// `part` of `whole` as a whole number, never 0 for a field that was met and never above 100.
fn percent(part: usize, whole: usize) -> u8 {
    if whole == 0 {
        return 0;
    }
    (((part * 100 + whole / 2) / whole).clamp(1, 100)) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::{doc, oid::ObjectId};

    fn field<'a>(sample: &'a Sample, path: &str) -> &'a SampledField {
        sample.fields.iter().find(|field| field.path == path).unwrap_or_else(|| panic!("{path} in {:?}", sample.fields.iter().map(|f| &f.path).collect::<Vec<_>>()))
    }

    fn sampled(documents: &[Document]) -> Sample {
        let mut sampler = Sampler::new();
        documents.iter().for_each(|document| sampler.add(document));
        sampler.finish()
    }

    #[test]
    fn a_field_that_is_an_int_and_a_double_lists_both_and_says_how_many_documents_have_it() {
        // 10 documents: 8 have `qty` (5 as int, 3 as double).
        let mut documents: Vec<Document> = (0..5).map(|n| doc! { "qty": n }).collect();
        documents.extend((0..3).map(|n| doc! { "qty": f64::from(n) + 0.5 }));
        documents.extend((0..2).map(|_| doc! { "other": true }));
        let sample = sampled(&documents);
        assert_eq!(sample.documents, 10);
        let qty = field(&sample, "qty");
        assert_eq!((qty.types.as_slice(), qty.percent), (["int", "double"].as_slice(), 80));
        assert_eq!(field(&sample, "other").percent, 20);
    }

    #[test]
    fn nested_documents_and_arrays_become_paths_down_to_the_depth_limit() {
        let id = ObjectId::new();
        let document = doc! {
            "_id": id,
            "address": { "city": "Hue", "geo": { "lat": 1.5, "deep": { "deeper": { "deepest": 1 } } } },
            "tags": ["a", "b"],
            "items": [ { "sku": "x", "qty": 1 }, { "sku": "y" } ],
            "mixed": [1, "one"],
        };
        let sample = sampled(&[document]);
        let paths: Vec<&str> = sample.fields.iter().map(|field| field.path.as_str()).collect();
        assert_eq!(
            paths,
            ["_id", "address", "address.city", "address.geo", "address.geo.lat", "address.geo.deep", "address.geo.deep.deeper", "tags", "tags[]", "items", "items[]", "items[].sku", "items[].qty", "mixed", "mixed[]"]
        );
        assert_eq!(field(&sample, "address.geo.deep.deeper").types, ["object"], "a field at the depth limit is a type, not a tree");
        assert_eq!(field(&sample, "tags[]").types, ["string"]);
        assert_eq!(field(&sample, "items[].sku").percent, 100, "a path counts once per document however many array elements have it");
        let mut mixed = field(&sample, "mixed[]").types.clone();
        mixed.sort_unstable();
        assert_eq!(mixed, ["int", "string"]);
        assert_eq!(field(&sample, "_id").types, ["objectId"]);
    }

    #[test]
    fn a_rare_field_is_never_zero_percent_and_an_empty_sample_has_no_fields() {
        let mut documents: Vec<Document> = (0..1000).map(|_| doc! { "a": 1 }).collect();
        documents[0].insert("rare", 1);
        assert_eq!(field(&sampled(&documents), "rare").percent, 1);
        assert_eq!(sampled(&[]), Sample::default());
    }

    #[test]
    fn a_document_met_twice_is_counted_once_by_its_id() {
        let mut sampler = Sampler::new();
        let results: Vec<bool> = [doc! { "_id": 1, "a": 1 }, doc! { "_id": 2 }, doc! { "_id": 1, "a": 1 }, doc! { "x": 1 }, doc! { "x": 1 }].iter().map(|document| sampler.add_unique(document)).collect();
        assert_eq!(results, [true, true, false, true, true], "only a repeated `_id` is a repeat");
        assert_eq!(sampler.finish().documents, 4);
    }

    #[test]
    fn the_request_is_a_sample_aggregate_of_at_most_one_page() {
        let request = sample_request(OperationId(7), "shop", "orders", 5000, 200);
        assert_eq!((request.kind.as_str(), request.database.as_deref(), request.object.as_deref(), request.offset, request.limit), ("mongo_aggregate", Some("shop"), Some("orders"), 200, 200));
        assert_eq!(request.payload["pipeline"][0]["$sample"]["size"], 1000, "the size is clamped");
        assert_eq!(sample_request(OperationId(7), "shop", "orders", 0, 0).payload["pipeline"][0]["$sample"]["size"], 1);
    }

    #[test]
    fn an_inspected_row_is_a_document_again() {
        let id = serde_json::json!({ "$oid": "66d4f84d0000000000000003" });
        let count = serde_json::json!({ "$numberInt": "3" });
        let name = serde_json::json!("x");
        let document = document_of([("_id", &id), ("n", &count), ("name", &name)]);
        assert!(matches!(document.get("_id"), Some(Bson::ObjectId(_))));
        assert_eq!(document.get("n"), Some(&Bson::Int32(3)));
        assert_eq!(document.get_str("name"), Ok("x"));
    }
}
