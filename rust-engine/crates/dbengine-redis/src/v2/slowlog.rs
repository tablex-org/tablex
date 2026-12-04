//! `redis.slowlog` (capability `query.redis_slowlog`) and the `slowlog_reset` mutation
//! (`mutation.slowlog_reset`).
//!
//! The commands run inside the driver: the console's classifier blocks `CONFIG` and treats `SLOWLOG` as a command that
//! needs confirmation, and both stay that way.
//!
//! `payload.action`:
//!
//! * `get` (default), `payload.count` (default 128, at most 10 000): the newest entries, newest first. Columns `id` Int64,
//!   `time` Int64 (unix milliseconds, the server's clock), `duration_us` Int64, `command` Utf8 (the arguments joined by
//!   a space, binary bytes shown as `\xNN`; the server itself keeps at most 32 arguments of 128 bytes each), `client`
//!   Utf8 and `client_name` Utf8 (both null before Redis 4.0, which logs neither).
//! * `summary`: one row, `len` Int64 (`SLOWLOG LEN`), `log_slower_than` Int64 and `max_len` Int64 (`CONFIG GET`; null
//!   when the server refuses `CONFIG`, as managed servers do: that is not an error).
//!
//! `slowlog_reset` runs `SLOWLOG RESET` and reports the entries it removed as `affected_rows`.

use super::cells::display;
use super::{query_output, redis_error, RedisPage};
use arrow_array::{ArrayRef, Int64Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema};
use engine_driver_kit::api::QueryRequest;
use engine_driver_kit::{BackendError, QueryOutput};
use redis::aio::MultiplexedConnection;
use redis::{FromRedisValue, Value};
use std::sync::Arc;

const DEFAULT_COUNT: u64 = 128;
const MAX_COUNT: u64 = 10_000;

/// A validated `redis.slowlog` request.
pub(super) enum Plan {
    Get { count: u64 },
    Summary,
}

impl Plan {
    pub(super) fn from_request(request: &QueryRequest) -> Result<Self, BackendError> {
        let bad = |message: String| BackendError::with_code("query.bad_request", message);
        match request
            .payload
            .get("action")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("get")
        {
            "get" => {
                let count = match request.payload.get("count") {
                    None | Some(serde_json::Value::Null) => DEFAULT_COUNT,
                    Some(value) => value
                        .as_u64()
                        .filter(|count| *count > 0)
                        .ok_or_else(|| bad("count must be a positive integer".into()))?,
                };
                Ok(Self::Get {
                    count: count.min(MAX_COUNT),
                })
            }
            "summary" => Ok(Self::Summary),
            other => Err(bad(format!(
                "redis.slowlog action must be get or summary, got `{other}`"
            ))),
        }
    }
}

/// One entry of `SLOWLOG GET`.
#[derive(Debug, PartialEq)]
struct Entry {
    id: i64,
    /// Unix seconds, as the server reports them.
    seconds: i64,
    duration_us: i64,
    command: String,
    client: Option<String>,
    client_name: Option<String>,
}

fn text(value: &Value) -> Option<String> {
    match value {
        Value::BulkString(bytes) => Some(display(bytes).into_owned()),
        Value::SimpleString(text) => Some(text.clone()),
        _ => None,
    }
}

/// The reply of `SLOWLOG GET`. An entry that is not shaped like one is skipped; a reply that is not an array is an
/// error. Redis before 4.0 sends four fields per entry (no client address or name); a client name may be empty
/// (`None`).
fn parse_entries(reply: &Value) -> Result<Vec<Entry>, BackendError> {
    let Value::Array(entries) = reply else {
        return Err(BackendError::new("SLOWLOG GET did not answer a list"));
    };
    Ok(entries
        .iter()
        .filter_map(|entry| {
            let Value::Array(fields) = entry else {
                return None;
            };
            let number = |at: usize| fields.get(at).and_then(|v| i64::from_redis_value(v).ok());
            let command = match fields.get(3) {
                Some(Value::Array(args)) => args
                    .iter()
                    .map(|arg| text(arg).unwrap_or_default())
                    .collect::<Vec<_>>()
                    .join(" "),
                Some(other) => text(other).unwrap_or_default(),
                None => String::new(),
            };
            let named = |at: usize| {
                fields
                    .get(at)
                    .and_then(text)
                    .filter(|value| !value.is_empty())
            };
            Some(Entry {
                id: number(0)?,
                seconds: number(1)?,
                duration_us: number(2)?,
                command,
                client: named(4),
                client_name: named(5),
            })
        })
        .collect())
}

/// `CONFIG GET name` as a number: RESP2 answers `[name, value]`, RESP3 a map. `None` for a refused or odd reply.
fn config_number(reply: &Value) -> Option<i64> {
    let value = match reply {
        Value::Array(items) => items.get(1)?,
        Value::Map(pairs) => &pairs.first()?.1,
        _ => return None,
    };
    text(value)?.trim().parse().ok()
}

fn entries_batch(entries: &[Entry]) -> Result<RecordBatch, BackendError> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("time", DataType::Int64, false),
        Field::new("duration_us", DataType::Int64, false),
        Field::new("command", DataType::Utf8, false),
        Field::new("client", DataType::Utf8, true),
        Field::new("client_name", DataType::Utf8, true),
    ]));
    let columns: Vec<ArrayRef> = vec![
        Arc::new(Int64Array::from_iter_values(entries.iter().map(|e| e.id))),
        Arc::new(Int64Array::from_iter_values(
            entries.iter().map(|e| e.seconds.saturating_mul(1000)),
        )),
        Arc::new(Int64Array::from_iter_values(
            entries.iter().map(|e| e.duration_us),
        )),
        Arc::new(StringArray::from_iter_values(
            entries.iter().map(|e| e.command.as_str()),
        )),
        Arc::new(StringArray::from_iter(
            entries.iter().map(|e| e.client.as_deref()),
        )),
        Arc::new(StringArray::from_iter(
            entries.iter().map(|e| e.client_name.as_deref()),
        )),
    ];
    RecordBatch::try_new(schema, columns).map_err(|error| BackendError::new(error.to_string()))
}

fn summary_batch(
    len: i64,
    log_slower_than: Option<i64>,
    max_len: Option<i64>,
) -> Result<RecordBatch, BackendError> {
    let schema = Arc::new(Schema::new(vec![
        Field::new("len", DataType::Int64, false),
        Field::new("log_slower_than", DataType::Int64, true),
        Field::new("max_len", DataType::Int64, true),
    ]));
    let columns: Vec<ArrayRef> = vec![
        Arc::new(Int64Array::from(vec![len])),
        Arc::new(Int64Array::from(vec![log_slower_than])),
        Arc::new(Int64Array::from(vec![max_len])),
    ];
    RecordBatch::try_new(schema, columns).map_err(|error| BackendError::new(error.to_string()))
}

async fn config_get(con: &mut MultiplexedConnection, name: &str) -> Option<i64> {
    let reply: Value = redis::cmd("CONFIG")
        .arg("GET")
        .arg(name)
        .query_async(con)
        .await
        .ok()?;
    config_number(&reply)
}

async fn slowlog_len(con: &mut MultiplexedConnection) -> Result<i64, BackendError> {
    redis::cmd("SLOWLOG")
        .arg("LEN")
        .query_async(con)
        .await
        .map_err(|error| redis_error("SLOWLOG LEN failed", error))
}

pub(super) async fn run(
    con: &mut MultiplexedConnection,
    plan: &Plan,
) -> Result<QueryOutput<RedisPage>, BackendError> {
    let context = RedisPage { db: 0, key: None };
    match plan {
        Plan::Get { count } => {
            let reply: Value = redis::cmd("SLOWLOG")
                .arg("GET")
                .arg(*count)
                .query_async(con)
                .await
                .map_err(|error| redis_error("SLOWLOG GET failed", error))?;
            let entries = parse_entries(&reply)?;
            let total = entries.len() as u64;
            Ok(query_output(
                entries_batch(&entries)?,
                total,
                false,
                true,
                context,
            ))
        }
        Plan::Summary => {
            let len = slowlog_len(con).await?;
            let threshold = config_get(con, "slowlog-log-slower-than").await;
            let max_len = config_get(con, "slowlog-max-len").await;
            Ok(query_output(
                summary_batch(len, threshold, max_len)?,
                1,
                false,
                true,
                context,
            ))
        }
    }
}

/// `SLOWLOG RESET`: the number of entries it removed.
pub(super) async fn reset(con: &mut MultiplexedConnection) -> Result<u64, BackendError> {
    let before = slowlog_len(con).await?;
    redis::cmd("SLOWLOG")
        .arg("RESET")
        .query_async::<()>(con)
        .await
        .map_err(|error| redis_error("SLOWLOG RESET failed", error))?;
    Ok(u64::try_from(before).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::Array;

    fn bulk(text: &str) -> Value {
        Value::BulkString(text.as_bytes().to_vec())
    }

    fn entry(id: i64, extra: Vec<Value>) -> Value {
        let mut fields = vec![
            Value::Int(id),
            Value::Int(1_700_000_000),
            Value::Int(15_000),
            Value::Array(vec![bulk("SET"), bulk("k"), bulk("v")]),
        ];
        fields.extend(extra);
        Value::Array(fields)
    }

    #[test]
    fn parses_modern_and_old_entries_and_binary_arguments() {
        let reply = Value::Array(vec![
            entry(7, vec![bulk("10.0.0.1:5000"), bulk("worker")]),
            // Redis 3: four fields, no client.
            entry(6, vec![]),
            // An empty client name is no name.
            entry(5, vec![bulk("10.0.0.1:5001"), bulk("")]),
            Value::Array(vec![
                Value::Int(4),
                Value::Int(1),
                Value::Int(2),
                Value::Array(vec![
                    bulk("SET"),
                    Value::BulkString(vec![0xac, 0xed, b'\\']),
                ]),
            ]),
            // Not an entry: skipped.
            Value::Nil,
        ]);
        let entries = parse_entries(&reply).unwrap();
        assert_eq!(entries.len(), 4);
        assert_eq!(
            entries[0],
            Entry {
                id: 7,
                seconds: 1_700_000_000,
                duration_us: 15_000,
                command: "SET k v".into(),
                client: Some("10.0.0.1:5000".into()),
                client_name: Some("worker".into()),
            }
        );
        assert_eq!(
            (entries[1].client.clone(), entries[1].client_name.clone()),
            (None, None)
        );
        assert_eq!(entries[2].client_name, None);
        assert_eq!(entries[3].command, "SET \\xac\\xed\\\\");
        assert!(parse_entries(&Value::Int(1)).is_err());
        assert!(parse_entries(&Value::Array(vec![])).unwrap().is_empty());
    }

    #[test]
    fn the_entries_page_has_typed_columns_and_millisecond_times() {
        let entries =
            parse_entries(&Value::Array(vec![entry(1, vec![bulk("c:1"), bulk("n")])])).unwrap();
        let batch = entries_batch(&entries).unwrap();
        let names: Vec<_> = batch
            .schema()
            .fields()
            .iter()
            .map(|f| f.name().clone())
            .collect();
        assert_eq!(
            names,
            [
                "id",
                "time",
                "duration_us",
                "command",
                "client",
                "client_name"
            ]
        );
        let time = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        assert_eq!(time.value(0), 1_700_000_000_000);
        assert_eq!(entries_batch(&[]).unwrap().num_rows(), 0);
    }

    #[test]
    fn config_replies_of_both_protocols_and_refusals_read_as_numbers() {
        assert_eq!(
            config_number(&Value::Array(vec![bulk("slowlog-max-len"), bulk("128")])),
            Some(128)
        );
        assert_eq!(
            config_number(&Value::Map(vec![(
                bulk("slowlog-log-slower-than"),
                bulk("10000")
            )])),
            Some(10_000)
        );
        assert_eq!(config_number(&Value::Array(vec![])), None);
        assert_eq!(config_number(&Value::Nil), None);
        assert_eq!(
            config_number(&Value::Array(vec![bulk("x"), bulk("not a number")])),
            None
        );
    }

    #[test]
    fn the_request_defaults_and_validates() {
        let request = |payload: serde_json::Value| QueryRequest {
            kind: "redis.slowlog".into(),
            operation_id: engine_driver_kit::api::OperationId(1),
            database: None,
            object: None,
            offset: 0,
            limit: 0,
            payload,
        };
        assert!(matches!(
            Plan::from_request(&request(serde_json::json!({}))),
            Ok(Plan::Get { count: 128 })
        ));
        assert!(matches!(
            Plan::from_request(&request(
                serde_json::json!({"action": "get", "count": 999_999})
            )),
            Ok(Plan::Get { count: 10_000 })
        ));
        assert!(matches!(
            Plan::from_request(&request(serde_json::json!({"action": "summary"}))),
            Ok(Plan::Summary)
        ));
        for refused in [
            serde_json::json!({"count": 0}),
            serde_json::json!({"count": "many"}),
            serde_json::json!({"action": "reset"}),
        ] {
            let error = Plan::from_request(&request(refused)).err().unwrap();
            assert_eq!(error.code.as_deref(), Some("query.bad_request"));
        }
    }

    #[test]
    fn the_summary_page_has_nullable_config_columns() {
        let batch = summary_batch(37, None, Some(128)).unwrap();
        assert_eq!(batch.num_rows(), 1);
        let threshold = batch
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        assert!(threshold.is_null(0));
        let max = batch
            .column(2)
            .as_any()
            .downcast_ref::<Int64Array>()
            .unwrap();
        assert_eq!(max.value(0), 128);
    }
}
