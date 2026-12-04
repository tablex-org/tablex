//! Test data for a MongoDB collection: the fields come from a sample of its documents (their top-level fields, each with the BSON
//! kind most of the documents give it; a nested document or an array is JSON), the cells are made by the same generators as a SQL
//! table's, and [`MongoWriter`] inserts them as documents, in batches, with the driver's raw `insert` command.

use std::sync::Arc;

use bson::{Bson, Document};
use engine_driver_api::MutationRequest;
use engine_driver_host::{DriverSession, LoaderError, QueryRunner};
use serde_json::{Map, Value};

use super::super::data_import::run::{BatchWriter, WriteFailure};
use super::super::structure_edit::apply::{ApplyControl, SessionSpec};
use super::infer::ColumnInfo;
use crate::mock_data::generators::limits;
use crate::mock_data::mongo::{document_of, inference_type};
use crate::mongo_sample::Sample;

/// What a run needs to know of the sampled collection.
#[derive(Debug, Clone, Default)]
pub(in crate::app) struct MongoShape {
    /// `(field, BSON type)` of the top-level fields, in the order of the sample.
    pub(in crate::app) kinds: Vec<(String, String)>,
    /// `_id` is an ObjectId the writer makes (the sample's `_id`s are ObjectIds).
    pub(in crate::app) mint_id: bool,
    /// The driver runs `insert` as a command; without it each document is its own request (slow).
    pub(in crate::app) command: bool,
}

impl MongoShape {
    /// The BSON type of `field`.
    pub(in crate::app) fn type_of(&self, field: &str) -> Option<&str> {
        self.kinds.iter().find(|(name, _)| name == field).map(|(_, kind)| kind.as_str())
    }

    /// `rows` as the documents of an `insertMany`, in relaxed Extended JSON, one per line.
    pub(in crate::app) fn review(&self, collection: &str, rows: &[Map<String, Value>]) -> Result<String, String> {
        let documents = rows
            .iter()
            .map(|row| {
                let document = document_of(row, &self.kinds, self.mint_id)?;
                serde_json::to_string(&Bson::Document(document).into_relaxed_extjson()).map(|line| format!("  {line}")).map_err(|error| error.to_string())
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(format!("db.{collection}.insertMany([\n{}\n])", documents.join(",\n")))
    }
}

/// The columns the wizard shows for a sample, and what the run needs: the top-level fields (a field of several types is the one most
/// documents give it; null is not a type to make), and `None` when the sample holds no document.
pub(super) fn shape_of(sample: &Sample, command: bool) -> Option<(Vec<ColumnInfo>, MongoShape)> {
    let mut infos = Vec::new();
    let mut shape = MongoShape { command, ..MongoShape::default() };
    for field in sample.fields.iter().filter(|field| !field.path.contains(['.', '['])) {
        let bson_type = field.types.iter().find(|name| **name != "null").or(field.types.first()).copied().unwrap_or("string");
        let data_type = inference_type(bson_type);
        // An ObjectId `_id` is made by the writer; any other `_id` is the unique key of the collection.
        let mint = field.path == "_id" && bson_type == "objectId";
        shape.mint_id |= mint;
        infos.push(ColumnInfo {
            name: field.path.clone(),
            data_type: data_type.to_owned(),
            // A kind no generator makes (a regex, a timestamp) is left null rather than filled with text.
            nullable: field.percent < 100 || field.types.contains(&"null") || data_type == "unsupported",
            has_default: false,
            automatic: mint,
            unique: field.path == "_id",
            reference: None,
            limits: limits(data_type),
            enum_values: None,
        });
        shape.kinds.push((field.path.clone(), bson_type.to_owned()));
    }
    (!infos.is_empty()).then_some((infos, shape))
}

/// The collection's session: `insert` batches, no transaction (a cancel stops after the batch in flight).
pub(super) struct MongoWriter {
    session: DriverSession,
    runner: QueryRunner,
    control: Arc<ApplyControl>,
    database: String,
    collection: String,
    shape: MongoShape,
    /// This session's own SSH tunnel, when the connection has one (after the session, which disconnects through it).
    _tunnel: Option<engine_connect::connect::LiveTunnel>,
}

impl MongoWriter {
    pub(super) fn open(spec: SessionSpec, database: String, collection: String, shape: MongoShape, control: Arc<ApplyControl>) -> Result<Self, String> {
        let (session, tunnel) = spec.open()?;
        let runner = session.query_runner().map_err(|error| error.to_string())?;
        Ok(Self { session, runner, control, database, collection, shape, _tunnel: tunnel })
    }

    fn failure(&self, error: &LoaderError) -> WriteFailure {
        if self.control.is_cancelled() {
            return WriteFailure::Cancelled;
        }
        WriteFailure::Lost(crate::sessions::redact_secrets(&error.to_string()))
    }

    /// One `insert` command of all `documents`, ordered: the first the server refuses stops the batch.
    fn insert_command(&mut self, documents: &[Document]) -> Result<u64, WriteFailure> {
        let documents: Vec<Value> = documents.iter().map(|document| Bson::Document(document.clone()).into_canonical_extjson()).collect();
        let request = serde_json::json!({
            "operation_id": self.runner.operation_id().0,
            "database": self.database,
            "command": { "insert": self.collection, "documents": documents, "ordered": true },
            "read_only": false,
        });
        let runner = self.runner.clone();
        let canceller: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = runner.cancel_operation();
        });
        self.control.register(canceller).map_err(|_| WriteFailure::Cancelled)?;
        let reply = self.runner.mongo_command(&request.to_string());
        self.control.clear_running();
        let text = reply.map_err(|error| self.failure(&error))?;
        let envelope: Value = serde_json::from_str(&text).map_err(|error| WriteFailure::Lost(format!("bad driver reply: {error}")))?;
        if envelope["ok"].as_bool() != Some(true) {
            let message = envelope["error"]["message"].as_str().unwrap_or("the driver refused the command");
            return Err(if self.control.is_cancelled() { WriteFailure::Cancelled } else { WriteFailure::Rejected(crate::sessions::redact_secrets(message)) });
        }
        let reply = &envelope["value"]["reply"];
        let inserted = number(&reply["n"]).unwrap_or(0);
        if let Some(error) = reply["writeErrors"].as_array().and_then(|errors| errors.first()) {
            let message = crate::sessions::redact_secrets(error["errmsg"].as_str().unwrap_or("the server refused a document"));
            return Err(if inserted > 0 { WriteFailure::Partial { applied: inserted, unknown: 0, message } } else { WriteFailure::Rejected(message) });
        }
        if number(&reply["ok"]) == Some(0) {
            return Err(WriteFailure::Rejected(crate::sessions::redact_secrets(reply["errmsg"].as_str().unwrap_or("the server refused the insert"))));
        }
        Ok(inserted)
    }

    /// A driver without `mongo.command`: one `insert` mutation a document.
    fn insert_each(&mut self, documents: &[Document]) -> Result<u64, WriteFailure> {
        for (done, document) in documents.iter().enumerate() {
            let failure = if self.control.is_cancelled() {
                Some(WriteFailure::Cancelled)
            } else {
                let sent = self.session.begin_operation().and_then(|operation| {
                    let request = MutationRequest {
                        operation_id: operation.id(),
                        kind: "insert".into(),
                        database: Some(self.database.clone()),
                        object: Some(self.collection.clone()),
                        identity: Value::Null,
                        payload: Bson::Document(document.clone()).into_canonical_extjson(),
                    };
                    self.session.mutate(&request)
                });
                sent.err().map(|error| self.failure(&error))
            };
            match failure {
                None => {}
                // The documents before it stay: it is a partly applied batch.
                Some(WriteFailure::Lost(message) | WriteFailure::Rejected(message)) if done > 0 => return Err(WriteFailure::Partial { applied: done as u64, unknown: 0, message }),
                Some(WriteFailure::Cancelled) if done > 0 => return Err(WriteFailure::Partial { applied: done as u64, unknown: 0, message: "cancelled".into() }),
                Some(failure) => return Err(failure),
            }
        }
        Ok(documents.len() as u64)
    }
}

/// A count of a reply, which is canonical Extended JSON (`{"$numberInt": "3"}`).
fn number(value: &Value) -> Option<u64> {
    let text = value.get("$numberInt").or_else(|| value.get("$numberLong")).or_else(|| value.get("$numberDouble")).and_then(Value::as_str);
    value.as_u64().or_else(|| value.as_f64().map(|number| number as u64)).or_else(|| text.and_then(|text| text.parse::<f64>().ok()).map(|number| number as u64))
}

impl BatchWriter for MongoWriter {
    fn begin(&mut self) -> Result<(), WriteFailure> {
        Ok(())
    }

    fn insert(&mut self, rows: Vec<Map<String, Value>>) -> (Vec<Map<String, Value>>, Result<u64, WriteFailure>) {
        if self.control.is_cancelled() {
            return (rows, Err(WriteFailure::Cancelled));
        }
        let documents = rows.iter().map(|row| document_of(row, &self.shape.kinds, self.shape.mint_id)).collect::<Result<Vec<_>, _>>();
        let result = match documents {
            Ok(documents) if self.shape.command => self.insert_command(&documents),
            Ok(documents) => self.insert_each(&documents),
            Err(message) => Err(WriteFailure::Rejected(message)),
        };
        (rows, result)
    }

    fn commit(&mut self) -> Result<(), WriteFailure> {
        Ok(())
    }

    fn rollback(&mut self) {}
}

impl Drop for MongoWriter {
    fn drop(&mut self) {
        let _ = self.session.disconnect();
    }
}

#[cfg(test)]
mod tests {
    use super::super::infer;
    use super::*;
    use crate::mock_data::generators::Kind;
    use crate::mongo_sample::SampledField;

    fn field(path: &str, types: &[&'static str], percent: u8) -> SampledField {
        SampledField { path: path.into(), types: types.to_vec(), percent }
    }

    #[test]
    fn the_sample_gives_the_top_level_fields_their_kinds() {
        let sample = Sample {
            documents: 100,
            fields: vec![
                field("_id", &["objectId"], 100),
                field("email", &["string"], 100),
                field("qty", &["int", "double"], 80),
                field("address", &["object"], 100),
                field("address.city", &["string"], 100),
                field("tags", &["array"], 100),
                field("tags[]", &["string"], 100),
                field("note", &["null", "string"], 100),
            ],
        };
        let (infos, shape) = shape_of(&sample, true).unwrap();
        let kinds: Vec<(&str, &str)> = shape.kinds.iter().map(|(name, kind)| (name.as_str(), kind.as_str())).collect();
        assert_eq!(kinds, [("_id", "objectId"), ("email", "string"), ("qty", "int"), ("address", "object"), ("tags", "array"), ("note", "string")]);
        assert!(shape.mint_id && shape.type_of("qty") == Some("int"));
        let by_name = |name: &str| infos.iter().find(|info| info.name == name).unwrap();
        assert!(by_name("_id").automatic, "an ObjectId _id is the writer's");
        assert!(by_name("qty").nullable && !by_name("email").nullable && by_name("note").nullable);
        // What each starts with: the type and the name decide, as in a table.
        let start = |name: &str| infer::infer(by_name(name)).0;
        assert_eq!((start("email"), start("qty"), start("address"), start("_id")), (Kind::Email, Kind::Integer, Kind::Json, Kind::Skip));
    }

    #[test]
    fn another_id_is_the_unique_key_and_a_kind_without_a_generator_is_not_filled_with_text() {
        let sample = Sample { documents: 3, fields: vec![field("_id", &["int"], 100), field("pattern", &["regex"], 100)] };
        let (infos, shape) = shape_of(&sample, false).unwrap();
        assert!(!shape.mint_id && !shape.command && infos[0].unique && !infos[0].automatic);
        assert_eq!(infer::infer(&infos[0]).0, Kind::Sequence);
        assert_eq!(infer::infer(&infos[1]).0, Kind::Null);
        assert!(shape_of(&Sample::default(), true).is_none());
    }

    #[test]
    fn a_reply_counts_in_canonical_json() {
        assert_eq!((number(&serde_json::json!({ "$numberInt": "3" })), number(&serde_json::json!(5)), number(&serde_json::json!({ "$numberDouble": "1.0" }))), (Some(3), Some(5), Some(1)));
    }
}
