//! The reply of `executeStreamingSql`: `PartialResultSet`s as they arrive, put back into whole values.
//!
//! * The service sends one JSON array of them, piece by piece; the emulator sends one `{"result":..}`
//!   object per line. Both are read ([`Splitter`]).
//! * A value may be cut anywhere (`chunkedValue`): strings are concatenated, lists too, with the two
//!   values at the seam merged the same way when they are of one kind. NULLs, booleans and numbers are
//!   never cut.
//! * A reply that stops before its end is an error, never a shorter result. It is not resumed: a
//!   `resumeToken` is only safe to use when the read can be shown to see the same data.

use crate::api::{server_error, ApiError};
use engine_gcloud::Reply;
use serde_json::Value;
use std::collections::VecDeque;

/// One `PartialResultSet` with its largest value is far below this.
const MAX_PART: usize = 256 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    /// `[{..},{..}]`
    Array,
    /// `{..}\n{..}`
    Lines,
}

/// Cuts a byte stream into its top-level JSON objects.
#[derive(Debug, Default)]
pub(crate) struct Splitter {
    buffer: Vec<u8>,
    /// Scanned up to here.
    at: usize,
    form: Option<Form>,
    closed: bool,
    depth: u32,
    in_string: bool,
    escaped: bool,
}

const NOT_JSON: &str = "the server's result stream is not the JSON it should be";

impl Splitter {
    pub(crate) fn push(&mut self, bytes: &[u8]) {
        self.buffer.extend_from_slice(bytes);
    }

    /// The next whole object, if the bytes so far hold one.
    pub(crate) fn next(&mut self) -> Result<Option<Vec<u8>>, &'static str> {
        // Between two objects, whatever separates them is dropped.
        if self.depth == 0 {
            let mut skip = 0;
            for byte in &self.buffer {
                match byte {
                    b' ' | b'\t' | b'\r' | b'\n' => {}
                    _ if self.closed => return Err(NOT_JSON),
                    b'[' if self.form.is_none() => self.form = Some(Form::Array),
                    b',' if self.form == Some(Form::Array) => {}
                    b']' if self.form == Some(Form::Array) => self.closed = true,
                    b'{' => break,
                    _ => return Err(NOT_JSON),
                }
                skip += 1;
            }
            self.buffer.drain(..skip);
            self.at = 0;
            if self.buffer.is_empty() {
                return Ok(None);
            }
            self.form.get_or_insert(Form::Lines);
        }
        while self.at < self.buffer.len() {
            let byte = self.buffer[self.at];
            self.at += 1;
            if self.in_string {
                if self.escaped {
                    self.escaped = false;
                } else if byte == b'\\' {
                    self.escaped = true;
                } else if byte == b'"' {
                    self.in_string = false;
                }
                continue;
            }
            match byte {
                b'"' => self.in_string = true,
                b'{' | b'[' => self.depth += 1,
                b'}' | b']' => {
                    self.depth = self.depth.checked_sub(1).ok_or(NOT_JSON)?;
                    if self.depth == 0 {
                        let rest = self.buffer.split_off(self.at);
                        self.at = 0;
                        return Ok(Some(std::mem::replace(&mut self.buffer, rest)));
                    }
                }
                _ => {}
            }
        }
        if self.buffer.len() > MAX_PART {
            return Err("one part of the result is larger than 256 MiB");
        }
        Ok(None)
    }

    /// Whether the reply, over now, ended where one does.
    pub(crate) fn complete(&self) -> bool {
        self.depth == 0
            && self.buffer.iter().all(u8::is_ascii_whitespace)
            && match self.form {
                Some(Form::Array) => self.closed,
                Some(Form::Lines) => true,
                None => false,
            }
    }
}

/// Whether two values at the seam of a cut list are halves of one.
fn halves(first: &Value, second: &Value) -> bool {
    matches!(
        (first, second),
        (Value::String(_), Value::String(_)) | (Value::Array(_), Value::Array(_)) | (Value::Object(_), Value::Object(_))
    )
}

/// The two halves of one value cut in two (the rules of `PartialResultSet.chunkedValue`).
fn merge(first: Value, second: Value) -> Option<Value> {
    match (first, second) {
        (Value::String(mut first), Value::String(second)) => {
            first.push_str(&second);
            Some(Value::String(first))
        }
        (Value::Array(mut first), Value::Array(second)) => {
            let mut second = second.into_iter().peekable();
            // A list may also be cut between two of its values: a NULL, a number, or another kind after
            // the last one is the next value, not its other half.
            if let (Some(tail), Some(head)) = (first.last(), second.peek()) {
                if halves(tail, head) {
                    let (tail, head) = (first.pop()?, second.next()?);
                    first.push(merge(tail, head)?);
                }
            }
            first.extend(second);
            Some(Value::Array(first))
        }
        (Value::Object(mut first), Value::Object(second)) => {
            for (name, value) in second {
                let merged = match first.remove(&name) {
                    Some(before) => merge(before, value)?,
                    None => value,
                };
                first.insert(name, merged);
            }
            Some(Value::Object(first))
        }
        _ => None,
    }
}

/// What the parts said besides their values.
#[derive(Debug, Default)]
pub(crate) struct Summary {
    /// `metadata`, from the first part.
    pub metadata: Value,
    /// `stats`, from the last.
    pub stats: Value,
    /// The precommit token with the highest sequence number.
    pub precommit_token: Option<Value>,
}

/// Puts the parts together.
#[derive(Debug, Default)]
pub(crate) struct Assembler {
    splitter: Splitter,
    /// The value the last part cut.
    cut: Option<Value>,
    parts: u64,
    pub summary: Summary,
}

fn stopped(reason: &str) -> ApiError {
    ApiError::Protocol(format!("the result stopped before its end: {reason}"))
}

impl Assembler {
    pub(crate) fn push(&mut self, bytes: &[u8]) {
        self.splitter.push(bytes);
    }

    /// The whole values of the next part that has arrived; `None` when more bytes are needed.
    pub(crate) fn next(&mut self) -> Result<Option<Vec<Value>>, ApiError> {
        let Some(object) = self.splitter.next().map_err(|reason| ApiError::Protocol(reason.into()))? else {
            return Ok(None);
        };
        let mut part: Value = serde_json::from_slice(&object).map_err(|_| ApiError::Protocol(NOT_JSON.into()))?;
        if part.get("error").is_some() {
            return Err(ApiError::Server(Box::new(server_error(200, &part))));
        }
        if let Some(result) = part.get_mut("result") {
            part = result.take();
        }
        let Value::Object(mut part) = part else {
            return Err(ApiError::Protocol(NOT_JSON.into()));
        };
        self.parts += 1;
        if let Some(metadata) = part.remove("metadata") {
            self.summary.metadata = metadata;
        }
        if let Some(stats) = part.remove("stats") {
            self.summary.stats = stats;
        }
        if let Some(token) = part.remove("precommitToken") {
            keep_latest(&mut self.summary.precommit_token, token);
        }
        let mut values = match part.remove("values") {
            Some(Value::Array(values)) => values,
            None => Vec::new(),
            Some(_) => return Err(ApiError::Protocol(NOT_JSON.into())),
        };
        if let Some(first) = self.cut.take() {
            if values.is_empty() {
                self.cut = Some(first);
            } else {
                let second = std::mem::take(&mut values[0]);
                values[0] = merge(first, second)
                    .ok_or_else(|| ApiError::Protocol("the server cut a value in a way that cannot be joined".into()))?;
                // The joined value is the last one too: it may be cut again.
            }
        }
        if part.get("chunkedValue").and_then(Value::as_bool) == Some(true) {
            match values.pop() {
                Some(last) => self.cut = Some(last),
                None if self.cut.is_some() => {}
                None => return Err(ApiError::Protocol(NOT_JSON.into())),
            }
        }
        Ok(Some(values))
    }

    /// The reply is over: whether all of the result was in it.
    pub(crate) fn finish(&self) -> Result<(), ApiError> {
        if self.parts == 0 {
            return Err(stopped("the server sent no result"));
        }
        if !self.splitter.complete() || self.cut.is_some() {
            return Err(stopped("the reply ended inside it"));
        }
        Ok(())
    }
}

/// Keeps the precommit token with the highest `seqNum`.
pub(crate) fn keep_latest(latest: &mut Option<Value>, token: Value) {
    let order = |token: &Value| token["seqNum"].as_i64().unwrap_or(0);
    if latest.as_ref().is_none_or(|latest| order(&token) >= order(latest)) {
        *latest = Some(token);
    }
}

/// A result stream: whole values as the reply brings them.
pub(crate) struct ResultStream {
    reply: Reply,
    assembler: Assembler,
    ready: VecDeque<Vec<Value>>,
    done: bool,
}

impl ResultStream {
    pub(crate) fn new(reply: Reply) -> Self {
        Self { reply, assembler: Assembler::default(), ready: VecDeque::new(), done: false }
    }

    pub(crate) fn summary(&self) -> &Summary {
        &self.assembler.summary
    }

    /// The next values; `None` once the whole result has arrived.
    pub(crate) fn next(&mut self, cancelled: &dyn Fn() -> bool) -> Result<Option<Vec<Value>>, ApiError> {
        loop {
            if let Some(values) = self.ready.pop_front() {
                return Ok(Some(values));
            }
            if self.done {
                return Ok(None);
            }
            if let Some(values) = self.assembler.next()? {
                return Ok(Some(values));
            }
            match self.reply.chunk(cancelled).map_err(ApiError::Transport)? {
                Some(bytes) => self.assembler.push(&bytes),
                None => {
                    self.assembler.finish()?;
                    self.done = true;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Every whole value of `bytes`, fed in pieces of `sizes`.
    fn read(pieces: &[&[u8]]) -> Result<(Vec<Value>, Summary), ApiError> {
        let mut assembler = Assembler::default();
        let mut values = Vec::new();
        for piece in pieces {
            assembler.push(piece);
            while let Some(part) = assembler.next()? {
                values.extend(part);
            }
        }
        assembler.finish()?;
        Ok((values, assembler.summary))
    }

    fn parts() -> Vec<Value> {
        vec![
            json!({"metadata": {"rowType": {"fields": []}}, "values": ["Hello", "W"], "chunkedValue": true, "resumeToken": "a"}),
            json!({"values": ["orl"], "chunkedValue": true}),
            json!({"values": ["d", ["a", ["b", "c"]]], "chunkedValue": true}),
            json!({"values": [[["d"], "}{\"\\ é"], null, [1, null]], "chunkedValue": true}),
            json!({"values": [[2], {"x": "1"}], "chunkedValue": true}),
            json!({"values": [{"x": "2", "y": true}], "stats": {"rowCountExact": "3"}, "precommitToken": {"seqNum": 2, "precommitToken": "b"}, "last": true}),
        ]
    }

    fn expected() -> Vec<Value> {
        vec![
            json!("Hello"),
            json!("World"),
            json!(["a", ["b", "cd"], "}{\"\\ é"]),
            Value::Null,
            json!([1, null, 2]),
            json!({"x": "12", "y": true}),
        ]
    }

    #[test]
    fn the_array_form_is_read_however_the_bytes_are_cut() {
        let text = Value::Array(parts()).to_string().replace("},{", "},\r\n {").into_bytes();
        let (values, summary) = read(&[&text]).unwrap();
        assert_eq!(values, expected());
        assert_eq!(summary.stats, json!({"rowCountExact": "3"}));
        assert_eq!(summary.precommit_token, Some(json!({"seqNum": 2, "precommitToken": "b"})));
        for cut in 0..=text.len() {
            let (first, second) = text.split_at(cut);
            assert_eq!(read(&[first, second]).unwrap_or_else(|error| panic!("cut at {cut}: {error:?}")).0, expected(), "cut at {cut}");
        }
        let bytes: Vec<&[u8]> = text.chunks(1).collect();
        assert_eq!(read(&bytes).unwrap().0, expected());
    }

    #[test]
    fn the_line_form_is_read_the_same() {
        let text: String = parts().into_iter().map(|part| format!("{}\n", json!({ "result": part }))).collect();
        for cut in 0..=text.len() {
            let (first, second) = text.as_bytes().split_at(cut);
            assert_eq!(read(&[first, second]).unwrap().0, expected(), "cut at {cut}");
        }
    }

    #[test]
    fn a_reply_that_stops_early_is_an_error_wherever_it_stops() {
        let text = Value::Array(parts()).to_string().into_bytes();
        for cut in 0..text.len() {
            assert!(read(&[&text[..cut]]).is_err(), "cut at {cut} passed for a whole reply");
        }
        // The line form has no end mark: what gives a cut away is a part that is not whole, or a cut value.
        let lines: String = parts().into_iter().map(|part| format!("{}\n", json!({ "result": part }))).collect();
        let last = lines.trim_end().rfind('\n').unwrap() + 1;
        assert!(read(&[&lines.as_bytes()[..last]]).is_err(), "a value is still cut");
        assert!(read(&[b""]).is_err());
        assert!(read(&[b"<html>"]).is_err());
        assert!(read(&[br#"[{"metadata":{}}] {"values":[1]}"#]).is_err());
    }

    #[test]
    fn an_error_in_the_stream_is_the_answer() {
        for text in [
            r#"[{"metadata":{},"values":["1"]},{"error":{"code":400,"status":"OUT_OF_RANGE","message":"division by zero"}}]"#,
            "{\"result\":{\"values\":[\"1\"]}}\n{\"error\":{\"code\":11,\"message\":\"division by zero\"}}\n",
        ] {
            let error = read(&[text.as_bytes()]).expect_err(text);
            assert_eq!((error.status(), error.message().as_str()), ("OUT_OF_RANGE", "division by zero (OUT_OF_RANGE)"));
        }
    }

    #[test]
    fn halves_that_do_not_fit_are_refused() {
        for text in [
            r#"[{"values":["a"],"chunkedValue":true},{"values":[1]}]"#,
            r#"[{"values":[true],"chunkedValue":true},{"values":[false]}]"#,
            r#"[{"values":[null],"chunkedValue":true},{"values":["a"]}]"#,
            r#"[{"values":["a"],"chunkedValue":true},{"values":[null]}]"#,
            r#"[{"values":[["a"]],"chunkedValue":true},{"values":["b"]}]"#,
        ] {
            assert!(read(&[text.as_bytes()]).is_err(), "{text}");
        }
    }

    /// Doubles a parser without exact rounding gets wrong in the last digit: one seen, and random ones.
    fn doubles() -> Vec<f64> {
        let mut doubles = vec![907.3038322028689, -0.0, f64::MAX, f64::MIN_POSITIVE, 5e-324];
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        while doubles.len() < 4000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let any = f64::from_bits(seed);
            if any.is_finite() {
                doubles.push(any);
            }
            doubles.push((seed >> 11) as f64 / (1_u64 << 53) as f64 * 1000.0);
        }
        doubles
    }

    #[test]
    fn every_double_arrives_as_the_one_that_was_sent() {
        let doubles = doubles();
        let text: Vec<String> = doubles.iter().map(|double| format!("{double:?}")).collect();
        // Plain and nested, as arrays of values are.
        let reply = format!("[{{\"values\":[{},[[{}]]]}}]", text.join(","), text.join(","));
        let (values, _) = read(&[reply.as_bytes()]).unwrap();
        let (plain, nested) = values.split_at(doubles.len());
        let nested = nested[0][0].as_array().unwrap();
        for (at, double) in doubles.iter().enumerate() {
            for read in [&plain[at], &nested[at]] {
                assert_eq!(read.as_f64().map(f64::to_bits), Some(double.to_bits()), "{double:?}");
            }
        }
    }

    #[test]
    fn inside_a_list_only_values_of_one_kind_are_joined() {
        for (first, second, whole) in [
            (json!([["abc", "def"]]), json!([[null, "ghi"]]), json!(["abc", "def", null, "ghi"])),
            (json!([["a"]]), json!([[1]]), json!(["a", 1])),
            (json!([[["a"]]]), json!([[null]]), json!([["a"], null])),
            (json!([[["a"]]]), json!([["b"]]), json!([["a"], "b"])),
            (json!([["a"]]), json!([[["b"]]]), json!(["a", ["b"]])),
            (json!([[1, null]]), json!([[2]]), json!([1, null, 2])),
            (json!([["a", ""]]), json!([["", "b"]]), json!(["a", "", "b"])),
        ] {
            let reply = json!([{ "values": first, "chunkedValue": true }, { "values": second }]).to_string();
            let (values, _) = read(&[reply.as_bytes()]).unwrap_or_else(|error| panic!("{reply}: {error:?}"));
            assert_eq!(values, [whole], "{reply}");
        }
    }

    /// The file's expected values are decoded ones: it writes `1` for a `1.0` sent, and `5` for an
    /// `INT64` that travels as `"5"`.
    fn same(expected: &Value, read: &Value) -> bool {
        match (expected, read) {
            (Value::Array(expected), Value::Array(read)) => {
                expected.len() == read.len() && expected.iter().zip(read).all(|(expected, read)| same(expected, read))
            }
            (Value::Number(expected), Value::Number(read)) => expected.as_f64() == read.as_f64(),
            (Value::Number(expected), Value::String(read)) => *read == expected.to_string(),
            (expected, read) => expected == read,
        }
    }

    /// Google's acceptance cases of `PartialResultSet.chunkedValue` (see the notice in the file).
    #[test]
    fn the_documented_ways_a_result_is_cut_are_all_read() {
        let file: Value = serde_json::from_str(include_str!("../tests/data/streaming-read-acceptance-test.json")).unwrap();
        let tests = file["tests"].as_array().unwrap();
        assert!(tests.len() > 10);
        for case in tests {
            let name = case["name"].as_str().unwrap();
            let chunks: Vec<&str> = case["chunks"].as_array().unwrap().iter().map(|chunk| chunk.as_str().unwrap()).collect();
            let array = format!("[{}]", chunks.join(","));
            let (values, summary) = read(&[array.as_bytes()]).unwrap_or_else(|error| panic!("{name}: {error:?}"));
            let width = summary.metadata["rowType"]["fields"].as_array().unwrap().len();
            let rows: Vec<Value> = values.chunks(width).map(|row| Value::Array(row.to_vec())).collect();
            assert!(same(&case["result"]["value"], &Value::Array(rows.clone())), "{name}: {rows:?}");
        }
    }
}
