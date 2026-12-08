//! `redis.pubsub` (capability `query.redis_pubsub`): Pub/Sub as a long poll over `open_query`.
//!
//! The app opens a **dedicated session** for it (never a connection's shared one) and calls `redis.pubsub` in a loop.
//! The first call opens a second TCP connection from the session's own `Client` (same URI, TLS and tunnel as the session),
//! splits it, and parks a reader task that moves every message into a bounded buffer; closing the session drops the
//! state, which stops the task and ends the subscriptions on the server.
//!
//! `payload`:
//!
//! * `subscribe`, `psubscribe`, `unsubscribe`, `punsubscribe`: lists of channel names / glob patterns. The change is
//!   applied first. A name already subscribed is left alone, so a caller may send its whole wanted set every time.
//! * `wait_ms` (default and most 1000): how long to wait for the first message when none is buffered. The call returns as
//!   soon as one is. A wait of at most one second keeps closing a session quick without an `operation.cancel`.
//! * `max` (default 500, most 1000): rows of the page. The page also stops at 8 MiB of payload.
//!
//! The page holds the oldest buffered messages first: `seq` Int64 (increases by one per message, so a gap is a drop),
//! `received_ms` Int64 (driver clock), `kind` Utf8 (`message` or `pmessage`), `pattern` Utf8 (null for `message`),
//! `channel` Binary, `payload` Binary (cut at 64 KiB), `truncated` Boolean and `dropped` Int64: the total of
//! messages the buffer dropped since the first call, the same on every row. No row is a timeout.
//!
//! The buffer keeps at most 10 000 messages and 16 MiB; past that the oldest are dropped and counted. A reader that
//! is slower than the server therefore costs messages, never memory.

use super::{query_output, redis_error, RedisPage};
use crate::RedisConn;
use arrow_array::builder::{BinaryBuilder, BooleanBuilder, Int64Builder, StringBuilder};
use arrow_array::{ArrayRef, RecordBatch};
use arrow_schema::{DataType, Field, Schema};
use engine_driver_kit::api::QueryRequest;
use engine_driver_kit::{BackendError, OperationGuard, QueryOutput};
use futures_util::StreamExt;
use redis::aio::PubSubSink;
use std::collections::{BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

pub(super) const MAX_MESSAGES: usize = 10_000;
pub(super) const MAX_BUFFER_BYTES: usize = 16 << 20;
/// A payload is kept up to this many bytes; the rest is cut and the message flagged `truncated`.
pub(super) const MAX_PAYLOAD: usize = 64 << 10;
const MAX_WAIT_MS: u64 = 1_000;
const DEFAULT_ROWS: usize = 500;
const MAX_ROWS: usize = 1_000;
/// A page stops growing once its payloads add up to this.
const MAX_PAGE_BYTES: usize = 8 << 20;
/// What a message costs besides its bytes.
const MESSAGE_OVERHEAD: usize = 96;

#[derive(Debug, PartialEq)]
pub(super) struct Message {
    seq: i64,
    received_ms: i64,
    pattern: Option<Vec<u8>>,
    channel: Vec<u8>,
    payload: Vec<u8>,
    truncated: bool,
}

impl Message {
    fn size(&self) -> usize {
        MESSAGE_OVERHEAD
            + self.channel.len()
            + self.payload.len()
            + self.pattern.as_ref().map_or(0, Vec::len)
    }
}

/// The messages waiting for the next poll, bounded in count and bytes.
#[derive(Debug)]
pub(super) struct Buffer {
    messages: VecDeque<Message>,
    bytes: usize,
    dropped: i64,
    next_seq: i64,
    max_messages: usize,
    max_bytes: usize,
}

impl Buffer {
    pub(super) fn new(max_messages: usize, max_bytes: usize) -> Self {
        Self {
            messages: VecDeque::new(),
            bytes: 0,
            dropped: 0,
            next_seq: 1,
            max_messages,
            max_bytes,
        }
    }

    /// Adds a message (its payload cut at [`MAX_PAYLOAD`]); the oldest ones go when a cap is passed.
    pub(super) fn push(
        &mut self,
        received_ms: i64,
        pattern: Option<Vec<u8>>,
        channel: Vec<u8>,
        mut payload: Vec<u8>,
    ) {
        let truncated = payload.len() > MAX_PAYLOAD;
        payload.truncate(MAX_PAYLOAD);
        let message = Message {
            seq: self.next_seq,
            received_ms,
            pattern,
            channel,
            payload,
            truncated,
        };
        self.next_seq += 1;
        self.bytes += message.size();
        self.messages.push_back(message);
        // The newest message always stays, however large.
        while self.messages.len() > 1
            && (self.messages.len() > self.max_messages || self.bytes > self.max_bytes)
        {
            if let Some(oldest) = self.messages.pop_front() {
                self.bytes -= oldest.size();
                self.dropped += 1;
            }
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// Takes the oldest messages: at most `rows`, and no more than [`MAX_PAGE_BYTES`] of payload (one is always taken).
    fn take(&mut self, rows: usize) -> Vec<Message> {
        let mut taken = Vec::new();
        let mut page_bytes = 0;
        while taken.len() < rows {
            let Some(next) = self.messages.front() else {
                break;
            };
            if !taken.is_empty() && page_bytes + next.payload.len() > MAX_PAGE_BYTES {
                break;
            }
            let message = self.messages.pop_front().expect("peeked above");
            self.bytes -= message.size();
            page_bytes += message.payload.len();
            taken.push(message);
        }
        taken
    }
}

/// What the reader task and the polls share.
struct Shared {
    buffer: Mutex<Buffer>,
    ready: tokio::sync::Notify,
    /// The server closed the subscription connection.
    ended: AtomicBool,
}

impl Shared {
    fn buffer(&self) -> std::sync::MutexGuard<'_, Buffer> {
        self.buffer.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The subscription connection of one driver session.
pub(crate) struct PubSubState {
    sink: PubSubSink,
    shared: Arc<Shared>,
    channels: BTreeSet<String>,
    patterns: BTreeSet<String>,
    reader: tokio::task::JoinHandle<()>,
}

impl Drop for PubSubState {
    /// Ends the reader, which drops the connection and so the subscriptions.
    fn drop(&mut self) {
        self.reader.abort();
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

impl PubSubState {
    async fn open(config: &crate::link::Config) -> Result<Self, BackendError> {
        let clients = config.pubsub_clients().await.map_err(BackendError::new)?;
        let mut failure = None;
        let mut connection = None;
        for client in &clients {
            match client.get_async_pubsub().await {
                Ok(opened) => {
                    connection = Some(opened);
                    break;
                }
                Err(error) => failure = Some(error),
            }
        }
        let Some(connection) = connection else {
            return Err(match failure {
                Some(error) => redis_error("Redis pub/sub connection failed", error),
                None => BackendError::new("Redis pub/sub connection failed: no node to subscribe on"),
            });
        };
        let (sink, mut stream) = connection.split();
        let shared = Arc::new(Shared {
            buffer: Mutex::new(Buffer::new(MAX_MESSAGES, MAX_BUFFER_BYTES)),
            ready: tokio::sync::Notify::new(),
            ended: AtomicBool::new(false),
        });
        let reader = {
            let shared = Arc::clone(&shared);
            tokio::spawn(async move {
                while let Some(message) = stream.next().await {
                    let channel = message.get_channel::<Vec<u8>>().unwrap_or_default();
                    let pattern = message.get_pattern::<Option<Vec<u8>>>().unwrap_or(None);
                    shared.buffer().push(
                        now_ms(),
                        pattern,
                        channel,
                        message.get_payload_bytes().to_vec(),
                    );
                    shared.ready.notify_one();
                }
                shared.ended.store(true, Ordering::Release);
                shared.ready.notify_one();
            })
        };
        Ok(Self {
            sink,
            shared,
            channels: BTreeSet::new(),
            patterns: BTreeSet::new(),
            reader,
        })
    }
}

/// What a subscription set needs to become `wanted`-plus-`add`-minus-`remove`: names to subscribe and to unsubscribe, in
/// the order given, each once. Removal is applied first, so a name in both ends up subscribed.
pub(super) fn diff(
    current: &BTreeSet<String>,
    add: &[String],
    remove: &[String],
) -> (Vec<String>, Vec<String>) {
    let mut seen = BTreeSet::new();
    let to_remove: Vec<String> = remove
        .iter()
        .filter(|name| current.contains(*name) && seen.insert(name.as_str()))
        .cloned()
        .collect();
    let mut seen = BTreeSet::new();
    let to_add: Vec<String> = add
        .iter()
        .filter(|name| {
            (!current.contains(*name) || to_remove.contains(name)) && seen.insert(name.as_str())
        })
        .cloned()
        .collect();
    (to_add, to_remove)
}

/// A validated `redis.pubsub` request.
pub(super) struct Plan {
    subscribe: Vec<String>,
    psubscribe: Vec<String>,
    unsubscribe: Vec<String>,
    punsubscribe: Vec<String>,
    wait: Duration,
    rows: usize,
}

impl Plan {
    pub(super) fn from_request(request: &QueryRequest) -> Result<Self, BackendError> {
        let bad = |message: String| BackendError::with_code("query.bad_request", message);
        let list = |name: &str| -> Result<Vec<String>, BackendError> {
            match request.payload.get(name) {
                None | Some(serde_json::Value::Null) => Ok(Vec::new()),
                Some(serde_json::Value::Array(items)) => items
                    .iter()
                    .map(|item| {
                        item.as_str()
                            .map(str::to_owned)
                            .ok_or_else(|| bad(format!("{name} must be a list of strings")))
                    })
                    .collect(),
                Some(_) => Err(bad(format!("{name} must be a list of strings"))),
            }
        };
        let number = |name: &str, default: u64| match request.payload.get(name) {
            None | Some(serde_json::Value::Null) => Ok(default),
            Some(value) => value
                .as_u64()
                .ok_or_else(|| bad(format!("{name} must be a non-negative integer"))),
        };
        Ok(Self {
            subscribe: list("subscribe")?,
            psubscribe: list("psubscribe")?,
            unsubscribe: list("unsubscribe")?,
            punsubscribe: list("punsubscribe")?,
            wait: Duration::from_millis(number("wait_ms", MAX_WAIT_MS)?.min(MAX_WAIT_MS)),
            rows: usize::try_from(number("max", DEFAULT_ROWS as u64)?)
                .unwrap_or(MAX_ROWS)
                .clamp(1, MAX_ROWS),
        })
    }
}

async fn apply(state: &mut PubSubState, plan: &Plan) -> Result<(), BackendError> {
    let failed = |what: &str| {
        let what = what.to_owned();
        move |error| redis_error(&format!("Redis {what} failed"), error)
    };
    let (add, remove) = diff(&state.channels, &plan.subscribe, &plan.unsubscribe);
    for name in remove {
        state
            .sink
            .unsubscribe(&name)
            .await
            .map_err(failed("UNSUBSCRIBE"))?;
        state.channels.remove(&name);
    }
    for name in add {
        state
            .sink
            .subscribe(&name)
            .await
            .map_err(failed("SUBSCRIBE"))?;
        state.channels.insert(name);
    }
    let (add, remove) = diff(&state.patterns, &plan.psubscribe, &plan.punsubscribe);
    for name in remove {
        state
            .sink
            .punsubscribe(&name)
            .await
            .map_err(failed("PUNSUBSCRIBE"))?;
        state.patterns.remove(&name);
    }
    for name in add {
        state
            .sink
            .psubscribe(&name)
            .await
            .map_err(failed("PSUBSCRIBE"))?;
        state.patterns.insert(name);
    }
    Ok(())
}

fn page(messages: &[Message], dropped: i64) -> Result<RecordBatch, BackendError> {
    let mut seq = Int64Builder::with_capacity(messages.len());
    let mut received = Int64Builder::with_capacity(messages.len());
    let mut kind = StringBuilder::new();
    let mut pattern = StringBuilder::new();
    let mut channel = BinaryBuilder::new();
    let mut payload = BinaryBuilder::new();
    let mut truncated = BooleanBuilder::with_capacity(messages.len());
    let mut total_dropped = Int64Builder::with_capacity(messages.len());
    for message in messages {
        seq.append_value(message.seq);
        received.append_value(message.received_ms);
        kind.append_value(if message.pattern.is_some() {
            "pmessage"
        } else {
            "message"
        });
        match &message.pattern {
            Some(text) => pattern.append_value(String::from_utf8_lossy(text)),
            None => pattern.append_null(),
        }
        channel.append_value(&message.channel);
        payload.append_value(&message.payload);
        truncated.append_value(message.truncated);
        total_dropped.append_value(dropped);
    }
    let schema = Arc::new(Schema::new(vec![
        Field::new("seq", DataType::Int64, false),
        Field::new("received_ms", DataType::Int64, false),
        Field::new("kind", DataType::Utf8, false),
        Field::new("pattern", DataType::Utf8, true),
        Field::new("channel", DataType::Binary, false),
        Field::new("payload", DataType::Binary, false),
        Field::new("truncated", DataType::Boolean, false),
        Field::new("dropped", DataType::Int64, false),
    ]));
    let columns: Vec<ArrayRef> = vec![
        Arc::new(seq.finish()),
        Arc::new(received.finish()),
        Arc::new(kind.finish()),
        Arc::new(pattern.finish()),
        Arc::new(channel.finish()),
        Arc::new(payload.finish()),
        Arc::new(truncated.finish()),
        Arc::new(total_dropped.finish()),
    ];
    RecordBatch::try_new(schema, columns).map_err(|error| BackendError::new(error.to_string()))
}

/// One poll: applies the subscription changes, waits up to `plan.wait` for a message when none is buffered, and answers
/// the buffered ones.
pub(super) async fn poll(
    connection: &RedisConn,
    plan: &Plan,
    operation: &mut OperationGuard<'_>,
) -> Result<QueryOutput<RedisPage>, BackendError> {
    let guard = connection.pubsub.lock().await;
    let mut active = operation.activate(guard)?;
    let slot: &mut Option<PubSubState> = &mut active;
    if slot.is_none() {
        *slot = Some(PubSubState::open(&connection.config).await?);
    }
    let state = slot.as_mut().expect("opened above");
    if let Err(error) = apply(state, plan).await {
        // The subscription connection is in an unknown state: the next call starts a new one.
        *slot = None;
        return Err(error);
    }
    let shared = Arc::clone(&state.shared);
    let deadline = tokio::time::Instant::now() + plan.wait;
    loop {
        if !shared.buffer().is_empty() {
            break;
        }
        if shared.ended.load(Ordering::Acquire) {
            *slot = None;
            return Err(BackendError::new("Redis closed the pub/sub connection"));
        }
        if tokio::time::timeout_at(deadline, shared.ready.notified())
            .await
            .is_err()
        {
            break;
        }
    }
    let (messages, dropped) = {
        let mut buffer = shared.buffer();
        (buffer.take(plan.rows), buffer.dropped)
    };
    let total = messages.len() as u64;
    Ok(query_output(
        page(&messages, dropped)?,
        total,
        false,
        true,
        RedisPage { db: 0, key: None },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::Array;

    fn strings(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn the_buffer_keeps_the_newest_messages_and_counts_what_it_drops() {
        let mut buffer = Buffer::new(3, usize::MAX);
        for n in 0..5u8 {
            buffer.push(i64::from(n), None, b"c".to_vec(), vec![n]);
        }
        assert_eq!(buffer.dropped, 2);
        let taken = buffer.take(10);
        assert_eq!(
            taken
                .iter()
                .map(|m| (m.seq, m.payload[0]))
                .collect::<Vec<_>>(),
            [(3, 2), (4, 3), (5, 4)],
            "the oldest two went; seq shows the gap"
        );
        assert!(buffer.is_empty());
        assert_eq!(buffer.bytes, 0);
    }

    #[test]
    fn the_buffer_is_bounded_in_bytes_and_keeps_the_newest_message_whatever_its_size() {
        let mut buffer = Buffer::new(usize::MAX, 4 * (MESSAGE_OVERHEAD + 1 + 100));
        for _ in 0..50 {
            buffer.push(0, None, b"c".to_vec(), vec![0; 100]);
        }
        assert_eq!(buffer.messages.len(), 4);
        assert_eq!(buffer.dropped, 46);
        // A message bigger than the whole budget still arrives.
        let mut tiny = Buffer::new(usize::MAX, 10);
        tiny.push(0, None, b"c".to_vec(), vec![0; 100]);
        assert_eq!(tiny.messages.len(), 1);
        assert_eq!(tiny.dropped, 0);
    }

    #[test]
    fn a_long_payload_is_cut_and_flagged() {
        let mut buffer = Buffer::new(10, usize::MAX);
        buffer.push(
            0,
            Some(b"p*".to_vec()),
            b"c".to_vec(),
            vec![7; MAX_PAYLOAD + 5],
        );
        buffer.push(0, None, b"c".to_vec(), vec![7; MAX_PAYLOAD]);
        let taken = buffer.take(10);
        assert_eq!(taken[0].payload.len(), MAX_PAYLOAD);
        assert!(taken[0].truncated);
        assert!(!taken[1].truncated);
    }

    #[test]
    fn a_page_takes_at_most_the_rows_and_the_page_bytes() {
        let mut buffer = Buffer::new(MAX_MESSAGES, usize::MAX);
        for _ in 0..10 {
            buffer.push(0, None, b"c".to_vec(), vec![0; 1]);
        }
        assert_eq!(buffer.take(4).len(), 4);
        assert_eq!(buffer.take(100).len(), 6);
        let mut big = Buffer::new(MAX_MESSAGES, usize::MAX);
        for _ in 0..400 {
            big.push(0, None, b"c".to_vec(), vec![0; MAX_PAYLOAD]);
        }
        // 64 KiB each: 128 fit in 8 MiB, the next would pass it.
        assert_eq!(big.take(1000).len(), MAX_PAGE_BYTES / MAX_PAYLOAD);
    }

    #[test]
    fn the_subscription_diff_is_idempotent_and_removes_first() {
        let current: BTreeSet<String> = ["a", "b"].iter().map(|s| (*s).to_owned()).collect();
        assert_eq!(
            diff(
                &current,
                &strings(&["a", "c", "c", "d"]),
                &strings(&["b", "zzz"])
            ),
            (strings(&["c", "d"]), strings(&["b"]))
        );
        // Sending the whole wanted set again changes nothing.
        assert_eq!(diff(&current, &strings(&["a", "b"]), &[]), (vec![], vec![]));
        // A name to remove and add again is cycled.
        assert_eq!(
            diff(&current, &strings(&["a"]), &strings(&["a"])),
            (strings(&["a"]), strings(&["a"]))
        );
    }

    #[test]
    fn the_request_is_validated_and_the_wait_is_capped() {
        let request = |payload: serde_json::Value| QueryRequest {
            kind: "redis.pubsub".into(),
            operation_id: engine_driver_kit::api::OperationId(1),
            database: None,
            object: None,
            offset: 0,
            limit: 0,
            payload,
        };
        let plan = Plan::from_request(&request(serde_json::json!({})))
            .ok()
            .unwrap();
        assert_eq!((plan.wait, plan.rows), (Duration::from_millis(1000), 500));
        let plan = Plan::from_request(&request(serde_json::json!({
            "subscribe": ["a"], "psubscribe": ["p.*"], "wait_ms": 60_000, "max": 1_000_000
        })))
        .ok()
        .unwrap();
        assert_eq!(plan.wait, Duration::from_millis(1000));
        assert_eq!(plan.rows, 1000);
        assert_eq!(
            (plan.subscribe, plan.psubscribe),
            (strings(&["a"]), strings(&["p.*"]))
        );
        for refused in [
            serde_json::json!({"subscribe": "a"}),
            serde_json::json!({"subscribe": [1]}),
            serde_json::json!({"wait_ms": -1}),
        ] {
            let error = Plan::from_request(&request(refused)).err().unwrap();
            assert_eq!(error.code.as_deref(), Some("query.bad_request"));
        }
    }

    #[test]
    fn the_page_carries_kind_pattern_and_the_dropped_total() {
        let mut buffer = Buffer::new(10, usize::MAX);
        buffer.push(5, Some(b"n.*".to_vec()), b"n.1".to_vec(), b"x".to_vec());
        buffer.push(6, None, b"n.2".to_vec(), vec![0xff]);
        let messages = buffer.take(10);
        let batch = page(&messages, 9).unwrap();
        assert_eq!(batch.num_rows(), 2);
        let text = |name: &str| {
            let column = batch.column_by_name(name).unwrap();
            arrow_array::cast::AsArray::as_string::<i32>(column).clone()
        };
        assert_eq!(text("kind").value(0), "pmessage");
        assert_eq!(text("kind").value(1), "message");
        assert!(text("pattern").is_null(1));
        assert_eq!(text("pattern").value(0), "n.*");
        assert_eq!(page(&[], 0).unwrap().num_rows(), 0);
    }
}
