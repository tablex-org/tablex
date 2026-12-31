//! The copy itself, off the UI thread: the keys are listed, read and written a page at a time, so what is held is a page and never the
//! database.
//!
//! A key goes as the server's own dump, which keeps it exactly. A server that does not take it (an older one, a service without `RESTORE`)
//! gets the key's elements instead, and once a whole page was refused the rest is not tried as a dump again.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use arrow_array::cast::AsArray;
use arrow_array::types::Int64Type;
use arrow_array::{Array, RecordBatch};
use engine_driver_api::{QueryRequest, NavigatorPage};
use serde_json::json;

use super::super::accounts::DriverCatalog;
use super::super::structure_edit::apply::SessionSpec;
use crate::redis::{display_key, encode_key, decode_key, KeyFilter};

/// The driver takes this many keys in one request.
const BATCH_KEYS: usize = 500;
/// Failures kept to show: the rest is only counted.
const SHOWN_FAILURES: usize = 5;

/// What is copied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) enum Keys {
    /// One key, by its base64 name.
    One(String),
    /// Those a filter leaves; without a pattern or a type, the whole database.
    Matching(KeyFilter),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct Job {
    pub(in crate::app) keys: Keys,
    pub(in crate::app) from: String,
    pub(in crate::app) to: String,
    pub(in crate::app) overwrite: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Form {
    Dump,
    Values,
}

impl Form {
    fn as_str(self) -> &'static str {
        match self {
            Self::Dump => "dump",
            Self::Values => "values",
        }
    }
}

/// A key as `redis.dump` answered it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Dumped {
    pub(super) key: Vec<u8>,
    pub(super) type_name: String,
    pub(super) ttl_ms: Option<i64>,
    pub(super) value: Option<Vec<u8>>,
    /// The consumer groups of the stream are not in the value.
    pub(super) without_groups: bool,
    pub(super) error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Outcome {
    Restored,
    Exists,
    Failed(String),
}

/// One side of the copy.
pub(super) trait KeyStore: Send {
    /// A page of the names (base64) `filter` leaves, and the cursor of the next one.
    fn list(&mut self, db: &str, filter: &KeyFilter, cursor: Option<String>) -> Result<(Vec<String>, Option<String>), String>;
    /// The first keys of `keys`, at least one.
    fn dump(&mut self, db: &str, keys: &[String], form: Form) -> Result<Vec<Dumped>, String>;
    /// One outcome per key.
    fn restore(&mut self, db: &str, keys: &[Dumped], form: Form, overwrite: bool) -> Result<Vec<Outcome>, String>;
}

/// How far it is, and at the end what became of it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::app) struct Counts {
    pub(in crate::app) copied: u64,
    pub(in crate::app) skipped: u64,
    pub(in crate::app) failed: u64,
    /// Streams that were written without their consumer groups.
    pub(in crate::app) without_groups: u64,
    /// The first failures: the key and why.
    pub(in crate::app) failures: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) enum End {
    Done,
    Stopped,
    Failed(String),
}

/// Shared with the dialog that shows it.
#[derive(Default)]
pub(in crate::app) struct Progress {
    counts: Mutex<Counts>,
    stop: AtomicBool,
}

impl Progress {
    pub(in crate::app) fn counts(&self) -> Counts {
        self.counts.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    /// The page in flight is finished, then it ends.
    pub(in crate::app) fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    pub(in crate::app) fn is_stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn count(&self, change: impl FnOnce(&mut Counts)) {
        change(&mut self.counts.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
    }

    fn failed(&self, key: &[u8], error: String) {
        self.count(|counts| {
            counts.failed += 1;
            if counts.failures.len() < SHOWN_FAILURES {
                counts.failures.push((display_key(key), error));
            }
        });
    }
}

/// The server takes no write at all: every other key would fail the same way.
fn refuses_every_write(error: &str) -> bool {
    ["READONLY", "MISCONF", "OOM", "NOAUTH", "NOPERM"].iter().any(|code| error.contains(code))
}

struct Copy<'a> {
    source: &'a mut dyn KeyStore,
    target: &'a mut dyn KeyStore,
    job: &'a Job,
    progress: &'a Progress,
    form: Form,
}

pub(super) fn run(source: &mut dyn KeyStore, target: &mut dyn KeyStore, job: &Job, progress: &Progress) -> End {
    let mut copy = Copy { source, target, job, progress, form: Form::Dump };
    match copy.all() {
        Ok(true) => End::Done,
        Ok(false) => End::Stopped,
        Err(error) => End::Failed(error),
    }
}

impl Copy<'_> {
    /// `false`: it was stopped before the end.
    fn all(&mut self) -> Result<bool, String> {
        let filter = match &self.job.keys {
            Keys::One(key) => return self.some(vec![key.clone()]),
            Keys::Matching(filter) => filter,
        };
        // A scan can name a key twice; copied again it would count as one that was there.
        let mut seen: HashSet<u64> = HashSet::new();
        let mut cursor = None;
        loop {
            if self.progress.is_stopping() {
                return Ok(false);
            }
            let (mut keys, next) = self.source.list(&self.job.from, filter, cursor)?;
            keys.retain(|key| {
                let mut hasher = DefaultHasher::new();
                key.hash(&mut hasher);
                seen.insert(hasher.finish())
            });
            for batch in keys.chunks(BATCH_KEYS) {
                if !self.some(batch.to_vec())? {
                    return Ok(false);
                }
            }
            match next {
                Some(next) => cursor = Some(next),
                None => return Ok(true),
            }
        }
    }

    fn some(&mut self, mut keys: Vec<String>) -> Result<bool, String> {
        while !keys.is_empty() {
            if self.progress.is_stopping() {
                return Ok(false);
            }
            let form = self.form;
            let page = self.source.dump(&self.job.from, &keys, form)?;
            if page.is_empty() || page.len() > keys.len() {
                return Err("the driver answered no key of those it was asked for".into());
            }
            keys.drain(..page.len());
            let refused = self.write(page, form)?;
            if !refused.is_empty() {
                self.as_values(refused)?;
            }
        }
        Ok(true)
    }

    /// Writes a page; the answer is what did not go as a dump, with the reason.
    fn write(&mut self, page: Vec<Dumped>, form: Form) -> Result<Vec<Dumped>, String> {
        let (ready, unread): (Vec<Dumped>, Vec<Dumped>) = page.into_iter().filter(|key| key.value.is_some() || key.error.is_some()).partition(|key| key.value.is_some());
        let mut refused = Vec::new();
        let refuse = |key: Dumped, error: String, refused: &mut Vec<Dumped>, progress: &Progress| match form {
            Form::Dump => refused.push(Dumped { value: None, error: Some(error), ..key }),
            Form::Values => progress.failed(&key.key, error),
        };
        for mut key in unread {
            let error = key.error.take().unwrap_or_default();
            refuse(key, error, &mut refused, self.progress);
        }
        if ready.is_empty() {
            return Ok(refused);
        }
        let outcomes = self.target.restore(&self.job.to, &ready, form, self.job.overwrite)?;
        if outcomes.len() != ready.len() {
            return Err("the driver did not say what became of each key".into());
        }
        let mut taken = false;
        for (key, outcome) in ready.into_iter().zip(outcomes) {
            match outcome {
                Outcome::Restored => {
                    taken = true;
                    self.progress.count(|counts| {
                        counts.copied += 1;
                        counts.without_groups += u64::from(key.without_groups);
                    });
                }
                Outcome::Exists => self.progress.count(|counts| counts.skipped += 1),
                Outcome::Failed(error) if refuses_every_write(&error) => return Err(error),
                Outcome::Failed(error) => {
                    // A server that takes no dump says so of every key.
                    if form == Form::Dump && !taken {
                        self.form = Form::Values;
                    }
                    refuse(key, error, &mut refused, self.progress);
                }
            }
        }
        if taken {
            self.form = form;
        }
        Ok(refused)
    }

    /// The keys that did not go as a dump, by their elements.
    fn as_values(&mut self, refused: Vec<Dumped>) -> Result<(), String> {
        let mut left: Vec<String> = refused.iter().map(|key| encode_key(&key.key)).collect();
        let mut at = 0;
        while !left.is_empty() {
            let mut page = self.source.dump(&self.job.from, &left, Form::Values)?;
            if page.is_empty() || page.len() > left.len() {
                return Err("the driver answered no key of those it was asked for".into());
            }
            left.drain(..page.len());
            for key in &mut page {
                // It has no elements to read (a type of a module): what the server said of the dump tells more.
                if key.error.is_some() {
                    key.error = refused[at].error.clone();
                }
                at += 1;
            }
            self.write(page, Form::Values)?;
        }
        Ok(())
    }
}

/// A session of the driver as one side of the copy.
pub(super) struct DriverStore(DriverCatalog);

fn failure(error: impl std::fmt::Display) -> String {
    crate::sessions::redact_secrets(&error.to_string())
}

impl DriverStore {
    pub(super) fn open(spec: SessionSpec) -> Result<Self, String> {
        DriverCatalog::open(spec).map(Self).map_err(|error| error.to_string())
    }

    fn query(&mut self, kind: &str, db: &str, payload: serde_json::Value) -> Result<RecordBatch, String> {
        let session = self.0.driver_session();
        let operation = session.begin_operation().map_err(failure)?;
        let request = QueryRequest { kind: kind.into(), operation_id: operation.id(), database: Some(db.to_owned()), object: None, offset: 0, limit: 0, payload };
        let page = session.open_query(&serde_json::to_string(&request).map_err(failure)?).map_err(failure)?;
        let read = session.acquire_arrow_page(page.page_id, 0, page.row_count).map_err(failure).and_then(|lease| {
            // SAFETY: the lease holds the Arrow C Data pair the driver exported for this page; import consumes it once.
            unsafe { lease.into_record_batch() }.map(|imported| imported.batch.clone()).map_err(failure)
        });
        let _ = session.release_page(page.page_id);
        read
    }
}

fn names_of(page: NavigatorPage) -> (Vec<String>, Option<String>) {
    let names = page.nodes.iter().filter_map(|node| node.payload.get("key_raw")?.as_str().map(str::to_owned)).collect();
    (names, page.next_cursor)
}

fn dumped_of(batch: &RecordBatch) -> Option<Vec<Dumped>> {
    let binary = |name: &str| batch.column_by_name(name)?.as_binary_opt::<i32>();
    let text = |name: &str| batch.column_by_name(name)?.as_string_opt::<i32>();
    let (keys, values) = (binary("key")?, binary("value")?);
    let (types, notes, errors) = (text("type")?, text("note")?, text("error")?);
    let ttls = batch.column_by_name("ttl_ms")?.as_primitive_opt::<Int64Type>()?;
    Some(
        (0..batch.num_rows())
            .map(|row| Dumped {
                key: keys.value(row).to_vec(),
                type_name: types.value(row).to_owned(),
                ttl_ms: (!ttls.is_null(row)).then(|| ttls.value(row)),
                value: (!values.is_null(row)).then(|| values.value(row).to_vec()),
                without_groups: !notes.is_null(row) && notes.value(row) == "stream_groups",
                error: (!errors.is_null(row)).then(|| errors.value(row).to_owned()),
            })
            .collect(),
    )
}

fn outcomes_of(batch: &RecordBatch) -> Option<Vec<Outcome>> {
    let outcomes = batch.column_by_name("outcome")?.as_string_opt::<i32>()?;
    let errors = batch.column_by_name("error")?.as_string_opt::<i32>()?;
    (0..batch.num_rows())
        .map(|row| match outcomes.value(row) {
            "restored" => Some(Outcome::Restored),
            "exists" => Some(Outcome::Exists),
            "failed" => Some(Outcome::Failed(failure(if errors.is_null(row) { "" } else { errors.value(row) }))),
            _ => None,
        })
        .collect()
}

impl KeyStore for DriverStore {
    fn list(&mut self, db: &str, filter: &KeyFilter, cursor: Option<String>) -> Result<(Vec<String>, Option<String>), String> {
        let mut payload = json!({ "database": db });
        filter.apply_to(&mut payload);
        let request = json!({ "database": db, "parent": null, "cursor": cursor, "limit": BATCH_KEYS, "payload": payload });
        self.0.driver_session().list_nav_nodes(&request.to_string()).map(names_of).map_err(failure)
    }

    fn dump(&mut self, db: &str, keys: &[String], form: Form) -> Result<Vec<Dumped>, String> {
        let batch = self.query("redis.dump", db, json!({ "keys_raw": keys, "form": form.as_str() }))?;
        dumped_of(&batch).ok_or_else(|| "the page of keys has an unexpected shape".into())
    }

    fn restore(&mut self, db: &str, keys: &[Dumped], form: Form, overwrite: bool) -> Result<Vec<Outcome>, String> {
        let entries: Vec<_> = keys.iter().map(|key| json!({ "key_raw": encode_key(&key.key), "type": key.type_name, "ttl_ms": key.ttl_ms, "value_raw": encode_key(key.value.as_deref().unwrap_or_default()) })).collect();
        let batch = self.query("redis.restore", db, json!({ "keys": entries, "form": form.as_str(), "overwrite": overwrite }))?;
        outcomes_of(&batch).ok_or_else(|| "the answer to the copied keys has an unexpected shape".into())
    }
}

/// The name of a key for the dialog.
pub(super) fn shown(key_raw: &str) -> String {
    decode_key(key_raw).map(|bytes| display_key(&bytes)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// A server of two keys a page that may refuse dumps, or every write, or lack the elements of a key.
    #[derive(Default)]
    struct Fake {
        keys: BTreeMap<Vec<u8>, String>,
        takes_no_dump: bool,
        refuses: Option<&'static str>,
        /// Asked in each form.
        dumps: usize,
        values: usize,
        /// Stops the copy at this listing.
        stop_at: Option<(usize, std::sync::Arc<Progress>)>,
        listings: usize,
    }

    impl Fake {
        fn with(names: &[&str]) -> Self {
            Self { keys: names.iter().map(|name| (name.as_bytes().to_vec(), format!("value of {name}"))).collect(), ..Self::default() }
        }
    }

    impl KeyStore for Fake {
        fn list(&mut self, _: &str, filter: &KeyFilter, cursor: Option<String>) -> Result<(Vec<String>, Option<String>), String> {
            self.listings += 1;
            if let Some((at, progress)) = &self.stop_at {
                if *at == self.listings {
                    progress.stop();
                }
            }
            let start: usize = cursor.map_or(0, |cursor| cursor.parse().unwrap());
            let names: Vec<String> = self.keys.keys().filter(|key| String::from_utf8_lossy(key).starts_with(filter.pattern.trim_end_matches('*'))).map(|key| encode_key(key)).collect();
            // The last key of a page comes again in the next one.
            let page = names.iter().skip(start.saturating_sub(1)).take(3).cloned().collect();
            Ok((page, (start + 2 < names.len()).then(|| (start + 2).to_string())))
        }

        fn dump(&mut self, _: &str, keys: &[String], form: Form) -> Result<Vec<Dumped>, String> {
            *if form == Form::Dump { &mut self.dumps } else { &mut self.values } += 1;
            Ok(keys
                .iter()
                .take(2)
                .map(|raw| {
                    let key = decode_key(raw).unwrap();
                    let value = self.keys.get(&key).map(|value| format!("{}:{value}", form.as_str()).into_bytes());
                    let module = form == Form::Values && key.starts_with(b"module");
                    Dumped {
                        type_name: if value.is_some() { "string" } else { "none" }.into(),
                        without_groups: form == Form::Values && key.starts_with(b"stream"),
                        error: module.then(|| "no elements".into()),
                        value: value.filter(|_| !module),
                        key,
                        ttl_ms: None,
                    }
                })
                .collect())
        }

        fn restore(&mut self, _: &str, keys: &[Dumped], form: Form, overwrite: bool) -> Result<Vec<Outcome>, String> {
            Ok(keys
                .iter()
                .map(|key| {
                    if let Some(error) = self.refuses {
                        return Outcome::Failed(error.into());
                    }
                    if self.keys.contains_key(&key.key) && !overwrite {
                        return Outcome::Exists;
                    }
                    if form == Form::Dump && (self.takes_no_dump || key.key.starts_with(b"module")) {
                        return Outcome::Failed("bad dump".into());
                    }
                    self.keys.insert(key.key.clone(), String::from_utf8(key.value.clone().unwrap()).unwrap());
                    Outcome::Restored
                })
                .collect())
        }
    }

    fn everything(overwrite: bool) -> Job {
        Job { keys: Keys::Matching(KeyFilter::default()), from: "0".into(), to: "1".into(), overwrite }
    }

    fn copy(source: &mut Fake, target: &mut Fake, job: &Job) -> (End, Counts) {
        let progress = Progress::default();
        (run(source, target, job, &progress), progress.counts())
    }

    #[test]
    fn every_key_goes_once_as_a_dump_and_one_that_is_there_is_skipped() {
        let mut source = Fake::with(&["a", "b", "c", "d", "e", "f", "g"]);
        let mut target = Fake::with(&["c"]);
        let (end, counts) = copy(&mut source, &mut target, &everything(false));
        assert_eq!((end, counts.copied, counts.skipped, counts.failed), (End::Done, 6, 1, 0));
        assert_eq!((target.keys.len(), target.keys[&b"c"[..]].as_str(), target.keys[&b"a"[..]].as_str()), (7, "value of c", "dump:value of a"));
        assert_eq!(source.values, 0);
        let (_, counts) = copy(&mut source, &mut target, &everything(true));
        assert_eq!((counts.copied, counts.skipped), (7, 0));
        assert_eq!(target.keys[&b"c"[..]], "dump:value of c");
    }

    #[test]
    fn a_server_that_takes_no_dump_gets_the_elements_and_is_not_asked_again() {
        let mut source = Fake::with(&["a", "b", "c", "d", "stream", "x", "y", "z"]);
        let mut target = Fake { takes_no_dump: true, ..Fake::default() };
        let (end, counts) = copy(&mut source, &mut target, &everything(false));
        assert_eq!((end, counts.copied, counts.failed, counts.without_groups), (End::Done, 8, 0, 1));
        assert!(target.keys.values().all(|value| value.starts_with("values:")));
        assert_eq!(source.dumps, 1, "one page told");
    }

    #[test]
    fn a_key_of_a_module_fails_alone_with_what_the_server_said_of_its_dump() {
        let mut source = Fake::with(&["a", "module", "z"]);
        let mut target = Fake::default();
        let (end, counts) = copy(&mut source, &mut target, &everything(false));
        assert_eq!((end, counts.copied, counts.failed), (End::Done, 2, 1));
        assert_eq!(counts.failures, [("module".to_owned(), "bad dump".to_owned())]);
        assert!(target.keys.values().all(|value| value.starts_with("dump:")), "the others still go as a dump");
    }

    #[test]
    fn a_server_that_takes_no_write_ends_it_at_once() {
        let mut target = Fake { refuses: Some("READONLY: You can't write against a read only replica."), ..Fake::default() };
        let (end, counts) = copy(&mut Fake::with(&["a", "b", "c", "d"]), &mut target, &everything(false));
        assert!(matches!(end, End::Failed(error) if error.starts_with("READONLY")));
        assert_eq!((counts.copied, counts.failed), (0, 0));
    }

    #[test]
    fn stop_ends_it_between_two_pages() {
        let progress = std::sync::Arc::new(Progress::default());
        let mut source = Fake { stop_at: Some((2, progress.clone())), ..Fake::with(&["a", "b", "c", "d", "e", "f"]) };
        let mut target = Fake::default();
        assert_eq!(run(&mut source, &mut target, &everything(false), &progress), End::Stopped);
        assert_eq!((progress.counts().copied, target.keys.len()), (3, 3));
    }

    #[test]
    fn one_key_and_a_namespace_take_only_what_they_name() {
        let mut source = Fake::with(&["user:1", "user:2", "zone"]);
        let mut target = Fake::default();
        let one = Job { keys: Keys::One(encode_key(b"zone")), ..everything(false) };
        assert_eq!(copy(&mut source, &mut target, &one).1.copied, 1);
        assert_eq!(source.listings, 0);
        let users = Job { keys: Keys::Matching(KeyFilter { pattern: "user:*".into(), ..KeyFilter::default() }), ..everything(false) };
        assert_eq!(copy(&mut source, &mut target, &users).1.copied, 2);
        // Gone since it was listed: nothing to copy, and no failure.
        let gone = Job { keys: Keys::One(encode_key(b"gone")), ..everything(false) };
        assert_eq!(copy(&mut source, &mut target, &gone), (End::Done, Counts::default()));
    }
}
