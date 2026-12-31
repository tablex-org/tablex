//! `redis.dump` and `redis.restore`: whole keys, to copy them to another database or server.
//!
//! `redis.dump` reads the keys of `payload.keys_raw` (base64), in order, and may answer fewer than it was asked for: a page holds about
//! [`PAGE_BYTES`]. The caller asks again for the rest; every page has at least one row. Columns:
//!
//! | column | |
//! |---|---|
//! | `key` Binary | |
//! | `type` Utf8 | what `TYPE` says; `none`: the key is gone |
//! | `ttl_ms` Int64 | null: it does not expire |
//! | `value` Binary | null when the key is gone or could not be read |
//! | `note` Utf8 | `stream_groups`: the consumer groups of the stream are not in `value` |
//! | `error` Utf8 | why the key could not be read |
//!
//! `payload.form` says what `value` is. `dump` (the default) is what `DUMP` answers: exact, and `RESTORE` of a server at least as new takes it.
//! `values` is the elements of the key (see [`pack`]), which any server takes: for an older one, and for a service that has no `DUMP`.
//!
//! `redis.restore` writes the keys of `payload.keys` (`[{key_raw, type, ttl_ms, value_raw}]`, what `redis.dump` answered in the same
//! `form`). A key that exists is left alone unless `payload.overwrite`. It answers one row per key: `outcome` Utf8 (`restored`, `exists`,
//! `failed`) and `error` Utf8. It is a query kind because a mutation answers one number, and it is never repeated on its own.

use super::{parse_db, query_output, redis_error, RedisPage};
use crate::{redis_key_raw_to_bytes, Conn};
use arrow_array::builder::BinaryBuilder;
use arrow_array::{ArrayRef, Int64Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema};
use engine_driver_kit::api::QueryRequest;
use engine_driver_kit::{BackendError, QueryOutput};
use redis::aio::ConnectionLike;
use redis::{Cmd, Pipeline, RedisError, Value};
use std::sync::Arc;

/// About how much one page of `redis.dump` holds: the values travel as base64 in the request that writes them.
const PAGE_BYTES: u64 = 8 << 20;
/// A key bigger than this is refused: it would be held several times over in memory.
const MAX_KEY_BYTES: u64 = 128 << 20;
const MAX_KEYS: usize = 1_000;
/// Elements written by one command of the `values` form.
const WRITE_CHUNK: usize = 1_000;

const TOO_BIG: &str = "the key is bigger than 128 MiB";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    Dump,
    Values,
}

fn bad(message: impl Into<String>) -> BackendError {
    BackendError::with_code("query.bad_request", message)
}

fn form_of(request: &QueryRequest) -> Result<Form, BackendError> {
    match request.payload.get("form").and_then(serde_json::Value::as_str) {
        None | Some("dump") => Ok(Form::Dump),
        Some("values") => Ok(Form::Values),
        Some(other) => Err(bad(format!("form must be dump or values, got `{other}`"))),
    }
}

/// The database is mandatory: a copy never lands in an unintended one.
fn db_of(request: &QueryRequest) -> Result<u32, BackendError> {
    request
        .database
        .as_ref()
        .map(|database| serde_json::Value::String(database.clone()))
        .as_ref()
        .or_else(|| request.payload.get("db"))
        .and_then(parse_db)
        .ok_or_else(|| bad("missing database (a Redis db index)"))
}

fn raw_of(value: Option<&serde_json::Value>, name: &str) -> Result<Vec<u8>, BackendError> {
    let raw = value.and_then(serde_json::Value::as_str).ok_or_else(|| bad(format!("{name} must be a base64 string")))?;
    redis_key_raw_to_bytes(raw).map_err(|error| bad(format!("{name}: {error}")))
}

fn list_of<'a>(request: &'a QueryRequest, name: &str) -> Result<&'a Vec<serde_json::Value>, BackendError> {
    let list = request.payload.get(name).and_then(serde_json::Value::as_array).ok_or_else(|| bad(format!("payload.{name} must be a list")))?;
    if list.is_empty() || list.len() > MAX_KEYS {
        return Err(bad(format!("payload.{name} takes 1 to {MAX_KEYS} keys")));
    }
    Ok(list)
}

/// A checked `redis.dump` request.
pub(super) struct DumpPlan {
    db: u32,
    keys: Vec<Vec<u8>>,
    form: Form,
}

impl DumpPlan {
    pub(super) fn from_request(request: &QueryRequest) -> Result<Self, BackendError> {
        let keys = list_of(request, "keys_raw")?.iter().map(|key| raw_of(Some(key), "keys_raw")).collect::<Result<_, _>>()?;
        Ok(Self { db: db_of(request)?, keys, form: form_of(request)? })
    }
}

struct Copied {
    key: Vec<u8>,
    type_name: String,
    ttl_ms: Option<i64>,
    value: Option<Vec<u8>>,
}

/// A checked `redis.restore` request.
pub(super) struct RestorePlan {
    db: u32,
    keys: Vec<Copied>,
    form: Form,
    overwrite: bool,
}

impl RestorePlan {
    pub(super) fn from_request(request: &QueryRequest) -> Result<Self, BackendError> {
        let form = form_of(request)?;
        let keys = list_of(request, "keys")?
            .iter()
            .map(|entry| {
                let key = raw_of(entry.get("key_raw"), "key_raw")?;
                if key.is_empty() {
                    return Err(bad("key_raw must not be empty"));
                }
                Ok(Copied {
                    key,
                    type_name: entry.get("type").and_then(serde_json::Value::as_str).unwrap_or_default().to_owned(),
                    // A key about to expire keeps a last moment: 0 would mean "never" to RESTORE.
                    ttl_ms: entry.get("ttl_ms").and_then(serde_json::Value::as_i64).map(|ttl| ttl.max(1)),
                    value: Some(raw_of(entry.get("value_raw"), "value_raw")?),
                })
            })
            .collect::<Result<_, BackendError>>()?;
        let overwrite = request.payload.get("overwrite").and_then(serde_json::Value::as_bool).unwrap_or(false);
        Ok(Self { db: db_of(request)?, keys, form, overwrite })
    }
}

/// Runs `commands`, each with an answer of its own: one that fails does not fail the others. A server gets them in one round trip; a cluster,
/// where the keys live on several nodes, one by one. `Err`: the connection, not a command.
async fn each(con: &mut Conn, db: u32, commands: Vec<Cmd>) -> Result<Vec<Result<Value, RedisError>>, BackendError> {
    let answer = |value: Value| match value {
        Value::ServerError(error) => Err(RedisError::from(error)),
        value => Ok(value),
    };
    if con.is_cluster() {
        con.select(db).await?;
        let mut answers = Vec::with_capacity(commands.len());
        for command in &commands {
            match con.req_packed_command(command).await {
                Err(error) if error.is_io_error() || error.is_connection_dropped() => return Err(redis_error("Redis copy failed", error)),
                Err(error) => answers.push(Err(error)),
                Ok(value) => answers.push(answer(value)),
            }
        }
        return Ok(answers);
    }
    let count = commands.len() + 1;
    let mut pipe = redis::pipe();
    pipe.cmd("SELECT").arg(db);
    for command in commands {
        pipe.add_command(command);
    }
    let mut values = con.req_packed_commands(&pipe, 0, count).await.map_err(|error| redis_error("Redis copy failed", error))?.into_iter();
    if let Some(Value::ServerError(error)) = values.next() {
        return Err(redis_error("Redis SELECT failed", error.into()));
    }
    Ok(values.map(answer).collect())
}

fn command(name: &str, key: &[u8]) -> Cmd {
    let mut command = redis::cmd(name);
    command.arg(key);
    command
}

pub(super) async fn dump(con: &mut Conn, plan: &DumpPlan) -> Result<QueryOutput<RedisPage>, BackendError> {
    let about = plan
        .keys
        .iter()
        .flat_map(|key| {
            let mut memory = redis::cmd("MEMORY");
            memory.arg("USAGE").arg(key);
            [command("TYPE", key), memory]
        })
        .collect();
    let mut about = each(con, plan.db, about).await?.into_iter();
    let (mut rows, mut bytes) = (Vec::new(), 0u64);
    // The keys this page reads, and why one is not read.
    let mut chosen: Vec<(&[u8], String, Option<&str>)> = Vec::new();
    for key in &plan.keys {
        let type_name = match about.next() {
            Some(Ok(value)) => redis::from_redis_value::<String>(&value).unwrap_or_default(),
            Some(Err(error)) => return Err(redis_error("Redis TYPE failed", error)),
            None => break,
        };
        // A service that does not answer MEMORY USAGE: taken as a small share of the page.
        let size = about.next().and_then(Result::ok).and_then(|value| redis::from_redis_value::<Option<u64>>(&value).ok().flatten()).unwrap_or(PAGE_BYTES / 64);
        let too_big = size > MAX_KEY_BYTES;
        if !chosen.is_empty() && !too_big && bytes + size > PAGE_BYTES {
            break;
        }
        bytes += if too_big { 0 } else { size };
        chosen.push((key, type_name, too_big.then_some(TOO_BIG)));
    }
    let reads: Vec<Cmd> = chosen
        .iter()
        .filter(|(_, type_name, refused)| type_name != "none" && refused.is_none())
        .flat_map(|(key, _, _)| match plan.form {
            Form::Dump => vec![command("PTTL", key), command("DUMP", key)],
            Form::Values => vec![command("PTTL", key)],
        })
        .collect();
    let mut answers = if reads.is_empty() { Vec::new() } else { each(con, plan.db, reads).await? }.into_iter();
    for (key, type_name, refused) in chosen {
        let mut row = Dumped { key: key.to_vec(), type_name, ttl_ms: None, value: None, note: None, error: refused.map(str::to_owned) };
        if row.type_name != "none" && refused.is_none() {
            let ttl = answers.next().and_then(Result::ok).and_then(|value| redis::from_redis_value::<i64>(&value).ok()).unwrap_or(-1);
            row.ttl_ms = (ttl >= 0).then_some(ttl);
            let value = match plan.form {
                Form::Dump => answers.next().unwrap_or(Ok(Value::Nil)).and_then(|value| redis::from_redis_value::<Option<Vec<u8>>>(&value)).map_err(|error| error.to_string()),
                Form::Values => read_values(con, plan.db, key, &row.type_name, &mut row.note).await?,
            };
            match value {
                Ok(Some(value)) => row.value = Some(value),
                // It expired between the two reads.
                Ok(None) => row.type_name = "none".into(),
                Err(error) => row.error = Some(error),
            }
        }
        rows.push(row);
    }
    let more = rows.len() < plan.keys.len();
    let total = rows.len() as u64;
    Ok(query_output(dump_batch(&rows), total, more, true, RedisPage { db: plan.db, key: None }))
}

struct Dumped {
    key: Vec<u8>,
    type_name: String,
    ttl_ms: Option<i64>,
    value: Option<Vec<u8>>,
    note: Option<&'static str>,
    error: Option<String>,
}

/// The elements of a key as one value, `Ok(None)` when it is gone. The outer error is the connection's.
async fn read_values(con: &mut Conn, db: u32, key: &[u8], type_name: &str, note: &mut Option<&'static str>) -> Result<Result<Option<Vec<u8>>, String>, BackendError> {
    let mut read = match type_name {
        "string" => command("GET", key),
        "hash" => command("HGETALL", key),
        "list" => command("LRANGE", key),
        "set" => command("SMEMBERS", key),
        "zset" => command("ZRANGE", key),
        "stream" => command("XRANGE", key),
        other => return Ok(Err(format!("a key of type `{other}` can only be copied to a server that takes its dump"))),
    };
    match type_name {
        "list" => read.arg(0).arg(-1),
        "zset" => read.arg(0).arg(-1).arg("WITHSCORES"),
        "stream" => read.arg("-").arg("+"),
        _ => &mut read,
    };
    let mut commands = vec![read];
    if type_name == "stream" {
        let mut groups = redis::cmd("XINFO");
        groups.arg("GROUPS").arg(key);
        commands.push(groups);
    }
    let mut answers = each(con, db, commands).await?.into_iter();
    let value = match answers.next() {
        Some(Ok(value)) => value,
        Some(Err(error)) => return Ok(Err(error.to_string())),
        None => return Ok(Ok(None)),
    };
    if matches!(answers.next(), Some(Ok(Value::Array(groups))) if !groups.is_empty()) {
        *note = Some("stream_groups");
    }
    let packed = (|| -> redis::RedisResult<Option<Vec<u8>>> {
        let mut items: Vec<Vec<u8>> = Vec::new();
        match type_name {
            "string" => match redis::from_redis_value::<Option<Vec<u8>>>(&value)? {
                // An empty string is a value; only a missing one is not.
                Some(text) => return Ok(Some(pack([text]))),
                None => return Ok(None),
            },
            "hash" => items.extend(redis::from_redis_value::<Vec<(Vec<u8>, Vec<u8>)>>(&value)?.into_iter().flat_map(|(field, value)| [field, value])),
            "zset" => items.extend(redis::from_redis_value::<Vec<(Vec<u8>, f64)>>(&value)?.into_iter().flat_map(|(member, score)| [member, score.to_string().into_bytes()])),
            "stream" => {
                for (id, fields) in redis::from_redis_value::<Vec<(Vec<u8>, Vec<(Vec<u8>, Vec<u8>)>)>>(&value)? {
                    items.extend([id, fields.len().to_string().into_bytes()]);
                    items.extend(fields.into_iter().flat_map(|(field, value)| [field, value]));
                }
                if items.is_empty() {
                    return Err((redis::ErrorKind::ClientError, "a stream without entries can only be copied to a server that takes its dump").into());
                }
            }
            _ => items = redis::from_redis_value(&value)?,
        }
        Ok((!items.is_empty()).then(|| pack(items)))
    })();
    Ok(packed.map_err(|error| error.to_string()))
}

/// Byte strings one after the other, each after its length (4 bytes, big endian). A string is itself; a hash its fields and values in turn; a
/// sorted set its members and scores; a stream, for each entry, the id, the number of fields, then the fields and values.
fn pack(items: impl IntoIterator<Item = Vec<u8>>) -> Vec<u8> {
    let mut packed = Vec::new();
    for item in items {
        // At most 512 MiB on the server, so it fits.
        packed.extend_from_slice(&(item.len() as u32).to_be_bytes());
        packed.extend_from_slice(&item);
    }
    packed
}

fn unpack(mut packed: &[u8]) -> Option<Vec<&[u8]>> {
    let mut items = Vec::new();
    while !packed.is_empty() {
        let (length, rest) = packed.split_first_chunk::<4>()?;
        let (item, rest) = rest.split_at_checked(u32::from_be_bytes(*length) as usize)?;
        items.push(item);
        packed = rest;
    }
    Some(items)
}

/// The commands that write a key from its elements, without its expiry.
fn write_commands(key: &[u8], type_name: &str, packed: &[u8]) -> Option<Vec<Cmd>> {
    let items = unpack(packed)?;
    let chunked = |name: &str, step: usize, swap: bool| -> Option<Vec<Cmd>> {
        (!items.is_empty() && items.len() % step == 0).then(|| {
            items
                .chunks(WRITE_CHUNK * step)
                .map(|chunk| {
                    let mut write = command(name, key);
                    for element in chunk.chunks(step) {
                        match element {
                            // ZADD takes the score before the member.
                            [member, score] if swap => write.arg(*score).arg(*member),
                            element => element.iter().fold(&mut write, |write, part| write.arg(*part)),
                        };
                    }
                    write
                })
                .collect()
        })
    };
    match type_name {
        "string" => {
            let [value] = items[..] else { return None };
            let mut write = command("SET", key);
            write.arg(value);
            Some(vec![write])
        }
        "hash" => chunked("HSET", 2, false),
        "list" => chunked("RPUSH", 1, false),
        "set" => chunked("SADD", 1, false),
        "zset" => chunked("ZADD", 2, true),
        "stream" => {
            let mut writes = Vec::new();
            let mut rest = &items[..];
            while let [id, count, after @ ..] = rest {
                let count: usize = std::str::from_utf8(count).ok()?.parse().ok()?;
                let (fields, after) = after.split_at_checked(count.checked_mul(2)?)?;
                let mut write = command("XADD", key);
                write.arg(*id);
                fields.iter().for_each(|part| {
                    write.arg(*part);
                });
                writes.push(write);
                rest = after;
            }
            (rest.is_empty() && !writes.is_empty()).then_some(writes)
        }
        _ => None,
    }
}

enum Outcome {
    Restored,
    Exists,
    Failed(String),
}

pub(super) async fn restore(con: &mut Conn, plan: &RestorePlan) -> Result<QueryOutput<RedisPage>, BackendError> {
    let outcomes = match plan.form {
        Form::Dump => {
            let writes = plan
                .keys
                .iter()
                .map(|copied| {
                    let mut write = command("RESTORE", &copied.key);
                    write.arg(copied.ttl_ms.unwrap_or(0)).arg(copied.value.as_deref().unwrap_or_default());
                    if plan.overwrite {
                        write.arg("REPLACE");
                    }
                    write
                })
                .collect();
            each(con, plan.db, writes)
                .await?
                .into_iter()
                .map(|answer| match answer {
                    Ok(_) => Outcome::Restored,
                    Err(error) if error.code() == Some("BUSYKEY") => Outcome::Exists,
                    Err(error) => Outcome::Failed(error.to_string()),
                })
                .collect::<Vec<_>>()
        }
        Form::Values => {
            let present = if plan.overwrite { Vec::new() } else { each(con, plan.db, plan.keys.iter().map(|copied| command("EXISTS", &copied.key)).collect()).await? };
            let mut outcomes = Vec::with_capacity(plan.keys.len());
            for (index, copied) in plan.keys.iter().enumerate() {
                outcomes.push(match present.get(index) {
                    Some(Ok(value)) if redis::from_redis_value::<u64>(value).unwrap_or(0) > 0 => Outcome::Exists,
                    Some(Err(error)) => Outcome::Failed(error.to_string()),
                    _ => write_values(con, plan, copied).await?,
                });
            }
            outcomes
        }
    };
    let words: Vec<(&str, Option<&str>)> = outcomes
        .iter()
        .map(|outcome| match outcome {
            Outcome::Restored => ("restored", None),
            Outcome::Exists => ("exists", None),
            Outcome::Failed(error) => ("failed", Some(error.as_str())),
        })
        .collect();
    let schema = Schema::new(vec![Field::new("outcome", DataType::Utf8, false), Field::new("error", DataType::Utf8, true)]);
    let columns: Vec<ArrayRef> = vec![Arc::new(StringArray::from_iter_values(words.iter().map(|(word, _)| *word))), Arc::new(StringArray::from_iter(words.iter().map(|(_, error)| *error)))];
    let batch = RecordBatch::try_new(Arc::new(schema), columns).expect("two columns of one length");
    let total = batch.num_rows() as u64;
    Ok(query_output(batch, total, false, true, RedisPage { db: plan.db, key: None }))
}

/// Writes one key from its elements in one transaction: a reader never sees half of it, and a write that fails leaves the old key.
async fn write_values(con: &mut Conn, plan: &RestorePlan, copied: &Copied) -> Result<Outcome, BackendError> {
    let Some(writes) = write_commands(&copied.key, &copied.type_name, copied.value.as_deref().unwrap_or_default()) else {
        return Ok(Outcome::Failed(format!("the value of a `{}` key could not be read", copied.type_name)));
    };
    let mut pipe: Pipeline = con.select_pipe(plan.db)?;
    pipe.atomic();
    pipe.add_command(command("DEL", &copied.key)).ignore();
    for write in writes {
        pipe.add_command(write).ignore();
    }
    if let Some(ttl) = copied.ttl_ms {
        let mut expire = command("PEXPIRE", &copied.key);
        expire.arg(ttl);
        pipe.add_command(expire).ignore();
    }
    match pipe.query_async::<()>(con).await {
        Ok(()) => Ok(Outcome::Restored),
        Err(error) if error.is_io_error() || error.is_connection_dropped() => Err(redis_error("Redis copy failed", error)),
        Err(error) => Ok(Outcome::Failed(error.to_string())),
    }
}

fn dump_batch(rows: &[Dumped]) -> RecordBatch {
    let mut keys = BinaryBuilder::new();
    let mut values = BinaryBuilder::new();
    for row in rows {
        keys.append_value(&row.key);
        values.append_option(row.value.as_deref());
    }
    let schema = Schema::new(vec![
        Field::new("key", DataType::Binary, false),
        Field::new("type", DataType::Utf8, false),
        Field::new("ttl_ms", DataType::Int64, true),
        Field::new("value", DataType::Binary, true),
        Field::new("note", DataType::Utf8, true),
        Field::new("error", DataType::Utf8, true),
    ]);
    let columns: Vec<ArrayRef> = vec![
        Arc::new(keys.finish()),
        Arc::new(StringArray::from_iter_values(rows.iter().map(|row| row.type_name.as_str()))),
        Arc::new(Int64Array::from_iter(rows.iter().map(|row| row.ttl_ms))),
        Arc::new(values.finish()),
        Arc::new(StringArray::from_iter(rows.iter().map(|row| row.note))),
        Arc::new(StringArray::from_iter(rows.iter().map(|row| row.error.as_deref()))),
    ];
    RecordBatch::try_new(Arc::new(schema), columns).expect("columns of one length")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redis_key_bytes_to_raw;
    use engine_driver_kit::api::OperationId;
    use serde_json::json;

    fn request(database: Option<&str>, payload: serde_json::Value) -> QueryRequest {
        QueryRequest { kind: "redis.dump".into(), operation_id: OperationId(1), database: database.map(str::to_owned), object: None, offset: 0, limit: 0, payload }
    }

    fn text(command: &Cmd) -> String {
        command
            .args_iter()
            .map(|arg| match arg {
                redis::Arg::Simple(bytes) => String::from_utf8_lossy(bytes).into_owned(),
                _ => "?".into(),
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn writes(type_name: &str, items: &[&str]) -> Option<Vec<String>> {
        write_commands(b"k", type_name, &pack(items.iter().map(|item| item.as_bytes().to_vec()))).map(|commands| commands.iter().map(text).collect())
    }

    #[test]
    fn a_packed_value_comes_back_whole_and_a_cut_one_does_not() {
        let items = vec![b"a".to_vec(), Vec::new(), vec![0, 255, 7]];
        let packed = pack(items.clone());
        assert_eq!(unpack(&packed).unwrap(), items.iter().map(Vec::as_slice).collect::<Vec<_>>());
        assert_eq!(unpack(&[]), Some(Vec::new()));
        assert_eq!(unpack(&packed[..packed.len() - 1]), None);
        assert_eq!(unpack(&[0, 0]), None);
    }

    #[test]
    fn every_type_is_written_with_its_own_command() {
        assert_eq!(writes("string", &["v"]).unwrap(), ["SET k v"]);
        assert_eq!(writes("string", &[""]).unwrap(), ["SET k "]);
        assert_eq!(writes("hash", &["f", "1", "g", "2"]).unwrap(), ["HSET k f 1 g 2"]);
        assert_eq!(writes("list", &["a", "b", "a"]).unwrap(), ["RPUSH k a b a"]);
        assert_eq!(writes("set", &["a"]).unwrap(), ["SADD k a"]);
        assert_eq!(writes("zset", &["m", "1.5", "n", "inf"]).unwrap(), ["ZADD k 1.5 m inf n"]);
        assert_eq!(writes("stream", &["1-0", "2", "a", "1", "a", "2", "2-0", "1", "b", "3"]).unwrap(), ["XADD k 1-0 a 1 a 2", "XADD k 2-0 b 3"]);
        let many: Vec<String> = (0..2_500).map(|n| n.to_string()).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        assert_eq!(writes("list", &many).unwrap().len(), 3);
        // Not what was packed for the type.
        for (type_name, items) in [("hash", &["f"][..]), ("string", &["a", "b"]), ("set", &[]), ("stream", &["1-0", "2", "a", "1"]), ("ReJSON-RL", &["x"])] {
            assert_eq!(writes(type_name, items), None, "{type_name}");
        }
    }

    #[test]
    fn a_request_names_its_database_its_keys_and_a_known_form() {
        let key = redis_key_bytes_to_raw(b"k\xff");
        let plan = DumpPlan::from_request(&request(Some("3"), json!({"keys_raw": [key]}))).ok().unwrap();
        assert_eq!((plan.db, plan.form, plan.keys), (3, Form::Dump, vec![b"k\xff".to_vec()]));
        for (database, payload) in [
            (None, json!({"keys_raw": [key]})),
            (Some("x"), json!({"keys_raw": [key]})),
            (Some("0"), json!({"keys_raw": []})),
            (Some("0"), json!({"keys_raw": vec![key.clone(); MAX_KEYS + 1]})),
            (Some("0"), json!({"keys_raw": ["%"]})),
            (Some("0"), json!({"keys_raw": [key], "form": "rdb"})),
        ] {
            assert_eq!(DumpPlan::from_request(&request(database, payload.clone())).err().unwrap().code.as_deref(), Some("query.bad_request"), "{payload}");
        }
        let entry = json!({"key_raw": key, "type": "string", "ttl_ms": 0, "value_raw": ""});
        let plan = RestorePlan::from_request(&request(Some("0"), json!({"keys": [entry], "form": "values"}))).ok().unwrap();
        assert!(!plan.overwrite && plan.keys[0].ttl_ms == Some(1), "an expiry of 0 would mean none");
        assert!(RestorePlan::from_request(&request(Some("0"), json!({"keys": [{"key_raw": key}]}))).is_err());
        assert!(RestorePlan::from_request(&request(Some("0"), json!({"keys": [{"key_raw": "", "value_raw": ""}]}))).is_err());
    }
}
