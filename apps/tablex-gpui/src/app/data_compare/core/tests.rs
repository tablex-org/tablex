//! The core of Data Compare without a server: how values compare, the merge over pages in memory, the script per dialect.

use std::sync::Arc;

use arrow_array::{ArrayRef, BooleanArray, Decimal128Array, FixedSizeBinaryArray, Float32Array, Float64Array, Int32Array, Int64Array, RecordBatch, StringArray, TimestampMicrosecondArray, TimestampSecondArray};
use arrow_schema::{DataType, Field, Schema};
use engine_driver_api::PageColumn;

use super::super::super::data_transfer::reader::{Page, PageFeed, Query, ReadError};
use super::super::super::structure_edit::apply::ApplyControl;
use super::merge::{merge, Run, SideRead};
use super::script::{script_text, ScriptOptions, ScriptTarget};
use super::value::{cells_equal, encode_page};
use super::{BoolStyle, CompareError, ColumnPlan, DiffRow, DiffStore, Kind, Plan, Side, Status, Tally};
use crate::connections::ConnectionKind;

fn one(array: ArrayRef, kind: Kind, narrow: bool, trim: bool) -> Vec<u8> {
    let name = "v";
    let batch = RecordBatch::try_new(Arc::new(Schema::new(vec![Field::new(name, array.data_type().clone(), true)])), vec![array]).expect("a batch");
    let columns = vec![PageColumn { id: name.into(), name: name.into(), data_type: "x".into(), nullable: true }];
    let plan = Plan { columns: vec![ColumnPlan { name: name.into(), source_name: name.into(), kind, narrow, trim, target_type: "x".into(), writable: true, identity: false, guard: true, boolean: BoolStyle::No }], key: Vec::new(), tolerance: 0.0 };
    let page = encode_page(&plan, Side::Source, &batch, &columns).expect("encoded");
    page.cell(0, 0).to_vec()
}

fn same(kind: Kind, a: ArrayRef, b: ArrayRef) -> bool {
    cells_equal(kind, 0.0, &one(a, kind, false, false), &one(b, kind, false, false))
}

#[test]
fn numbers_are_the_same_whatever_their_type_or_scale() {
    let int: ArrayRef = Arc::new(Int32Array::from(vec![Some(1), Some(100), None]));
    let decimal: ArrayRef = Arc::new(Decimal128Array::from(vec![Some(100), Some(10000), None]).with_precision_and_scale(10, 2).unwrap());
    assert!(same(Kind::Number, int.clone(), decimal.clone()), "1 and 1.00 are one value");
    // The second and third rows too.
    let batch_a = RecordBatch::try_from_iter([("v", int)]).unwrap();
    let batch_b = RecordBatch::try_from_iter([("v", decimal)]).unwrap();
    let columns = vec![PageColumn { id: "v".into(), name: "v".into(), data_type: "x".into(), nullable: true }];
    let plan = Plan { columns: vec![ColumnPlan { name: "v".into(), source_name: "v".into(), kind: Kind::Number, narrow: false, trim: false, target_type: "x".into(), writable: true, identity: false, guard: true, boolean: BoolStyle::No }], key: Vec::new(), tolerance: 0.0 };
    let a = encode_page(&plan, Side::Source, &batch_a, &columns).unwrap();
    let b = encode_page(&plan, Side::Target, &batch_b, &columns).unwrap();
    assert_eq!(a.cell(1, 0), b.cell(1, 0));
    assert_eq!(a.cell(2, 0), b.cell(2, 0), "NULL is NULL");
    assert_ne!(a.cell(0, 0), a.cell(2, 0), "NULL is not a value");
    // A boolean is 0 or 1; 0.50 is 0.5; 10 is not 1.
    assert!(same(Kind::Number, Arc::new(BooleanArray::from(vec![true])), Arc::new(Int32Array::from(vec![1]))));
    assert!(!same(Kind::Number, Arc::new(Int32Array::from(vec![10])), Arc::new(Int32Array::from(vec![1]))));
    assert!(same(Kind::Number, Arc::new(StringArray::from(vec!["0.50"])), Arc::new(Decimal128Array::from(vec![5]).with_precision_and_scale(3, 1).unwrap())));
}

#[test]
fn floats_ignore_the_sign_of_zero_nan_and_a_narrow_side_and_take_a_tolerance() {
    let f = |v: f64| -> ArrayRef { Arc::new(Float64Array::from(vec![v])) };
    assert!(same(Kind::Float, f(0.0), f(-0.0)));
    assert!(same(Kind::Float, f(f64::NAN), f(-f64::NAN)));
    assert!(!same(Kind::Float, f(1.0), f(1.0000001)));
    // 0.1 as a 32-bit float is not 0.1 as a double, unless both are rounded to 32 bits.
    let narrow: ArrayRef = Arc::new(Float32Array::from(vec![0.1f32]));
    assert!(!cells_equal(Kind::Float, 0.0, &one(narrow.clone(), Kind::Float, false, false), &one(f(0.1), Kind::Float, false, false)));
    assert!(cells_equal(Kind::Float, 0.0, &one(narrow, Kind::Float, true, false), &one(f(0.1), Kind::Float, true, false)));
    // The tolerance is absolute and only for floats.
    let (a, b) = (one(f(1.0), Kind::Float, false, false), one(f(1.0004), Kind::Float, false, false));
    assert!(cells_equal(Kind::Float, 0.001, &a, &b));
    assert!(!cells_equal(Kind::Float, 0.0001, &a, &b));
    assert!(!cells_equal(Kind::Number, 0.5, &one(Arc::new(Int32Array::from(vec![1])), Kind::Number, false, false), &one(Arc::new(Int32Array::from(vec![2])), Kind::Number, false, false)));
    // A decimal on one side and a float on the other compare as floats.
    assert!(same(Kind::Float, f(2.5), Arc::new(Decimal128Array::from(vec![250]).with_precision_and_scale(5, 2).unwrap())));
}

#[test]
fn instants_are_microseconds_whatever_the_unit_and_text_trims_only_a_char_column() {
    let seconds: ArrayRef = Arc::new(TimestampSecondArray::from(vec![1_700_000_000]));
    let micros: ArrayRef = Arc::new(TimestampMicrosecondArray::from(vec![1_700_000_000_000_000]));
    assert!(same(Kind::Instant, seconds, micros.clone()));
    assert!(!same(Kind::Instant, micros, Arc::new(TimestampMicrosecondArray::from(vec![1_700_000_000_000_001]))));
    let padded: ArrayRef = Arc::new(StringArray::from(vec!["ab   "]));
    let plain: ArrayRef = Arc::new(StringArray::from(vec!["ab"]));
    assert!(!same(Kind::Text, padded.clone(), plain.clone()));
    assert_eq!(one(padded, Kind::Text, false, true), one(plain, Kind::Text, false, true));
    // Case is a difference.
    assert!(!same(Kind::Text, Arc::new(StringArray::from(vec!["AB"])), Arc::new(StringArray::from(vec!["ab"]))));
}

#[test]
fn a_uuid_is_the_same_as_bytes_or_as_text_with_or_without_dashes() {
    let bytes: Vec<u8> = (1..=16).collect();
    let fixed: ArrayRef = Arc::new(FixedSizeBinaryArray::try_from_iter(std::iter::once(bytes)).unwrap());
    let text: ArrayRef = Arc::new(StringArray::from(vec!["01020304-0506-0708-090A-0B0C0D0E0F10"]));
    let bare: ArrayRef = Arc::new(StringArray::from(vec!["0102030405060708090a0b0c0d0e0f10"]));
    assert!(same(Kind::Uuid, fixed, text.clone()));
    assert!(same(Kind::Uuid, text, bare));
}

#[test]
fn keys_sort_as_the_values_do() {
    fn keys(array: ArrayRef, kind: Kind) -> Vec<Vec<u8>> {
        let batch = RecordBatch::try_from_iter([("k", array)]).unwrap();
        let columns = vec![PageColumn { id: "k".into(), name: "k".into(), data_type: "x".into(), nullable: false }];
        let plan = Plan { columns: vec![ColumnPlan { name: "k".into(), source_name: "k".into(), kind, narrow: false, trim: false, target_type: "x".into(), writable: true, identity: false, guard: true, boolean: BoolStyle::No }], key: vec![0], tolerance: 0.0 };
        let page = encode_page(&plan, Side::Source, &batch, &columns).unwrap();
        (0..page.rows).map(|row| page.key(row).to_vec()).collect()
    }
    let ascending = |keys: Vec<Vec<u8>>| keys.windows(2).all(|pair| pair[0] < pair[1]);
    assert!(ascending(keys(Arc::new(Int64Array::from(vec![i64::MIN, -10, -1, 0, 1, 9, 10, 100, i64::MAX])), Kind::Number)));
    assert!(ascending(keys(Arc::new(Decimal128Array::from(vec![-1500, -150, -1, 0, 1, 50, 100, 1000]).with_precision_and_scale(10, 2).unwrap()), Kind::Number)));
    assert!(ascending(keys(Arc::new(StringArray::from(vec!["", "a", "a\0", "a\0b", "ab", "b"])), Kind::Text)));
    assert!(ascending(keys(Arc::new(Float64Array::from(vec![-1e9, -1.5, -0.25, 0.0, 0.25, 7.0])), Kind::Float)));
    assert!(ascending(keys(Arc::new(TimestampSecondArray::from(vec![-5, 0, 5])), Kind::Instant)));
    // 1 and 1.00 are one key.
    let a = keys(Arc::new(Int64Array::from(vec![1])), Kind::Number);
    let b = keys(Arc::new(Decimal128Array::from(vec![100]).with_precision_and_scale(5, 2).unwrap()), Kind::Number);
    assert_eq!(a, b);
}

#[test]
fn a_null_key_is_refused_and_a_missing_column_is_named() {
    let batch = RecordBatch::try_from_iter([("k", Arc::new(Int64Array::from(vec![Some(1), None])) as ArrayRef)]).unwrap();
    let columns = vec![PageColumn { id: "k".into(), name: "k".into(), data_type: "x".into(), nullable: true }];
    let column = |name: &str| ColumnPlan { name: name.into(), source_name: name.into(), kind: Kind::Number, narrow: false, trim: false, target_type: "x".into(), writable: true, identity: false, guard: true, boolean: BoolStyle::No };
    let plan = Plan { columns: vec![column("k")], key: vec![0], tolerance: 0.0 };
    assert_eq!(encode_page(&plan, Side::Target, &batch, &columns).err(), Some(CompareError::KeyNull(Side::Target, "k".into())));
    let plan = Plan { columns: vec![column("other")], key: vec![0], tolerance: 0.0 };
    assert_eq!(encode_page(&plan, Side::Source, &batch, &columns).err(), Some(CompareError::MissingColumn(Side::Source, "other".into())));
}

// ---- merge ----------------------------------------------------------------------------------------------------

/// A table in memory: `(id, name)` rows already in key order, paged like a driver does with a page size of its own.
struct TableFeed {
    rows: Vec<(i64, Option<String>)>,
    page: usize,
    fetches: usize,
    control: Option<(usize, Arc<ApplyControl>)>,
    events: Vec<&'static str>,
}

impl TableFeed {
    fn new(rows: &[(i64, Option<&str>)], page: usize) -> Self {
        Self { rows: rows.iter().map(|(id, name)| (*id, name.map(str::to_owned))).collect(), page, fetches: 0, control: None, events: Vec::new() }
    }

    fn range(from: i64, to: i64, page: usize) -> Self {
        Self { rows: (from..=to).map(|id| (id, Some(format!("n{id}")))).collect(), page, fetches: 0, control: None, events: Vec::new() }
    }
}

impl PageFeed for TableFeed {
    fn begin_table(&mut self) -> super::super::super::data_transfer::reader::SnapshotState {
        self.events.push("begin");
        super::super::super::data_transfer::reader::SnapshotState::Held
    }

    fn end_table(&mut self) {
        self.events.push("end");
    }

    fn fetch(&mut self, _query: &Query, offset: u64, limit: u64) -> Result<Page, ReadError> {
        self.fetches += 1;
        if let Some((at, control)) = &self.control {
            if self.fetches == *at {
                control.cancel();
            }
        }
        // A read by key asks for the rows after the last key (`"id" > 2`), never by offset: the rows are filtered as a server would.
        let after = _query.sql.split_once("\"id\" > ").map(|(_, rest)| rest.chars().take_while(char::is_ascii_digit).collect::<String>().parse::<i64>().unwrap_or(0));
        let kept: Vec<(i64, Option<String>)> = self.rows.iter().filter(|(id, _)| after.is_none_or(|after| *id > after)).cloned().collect();
        let start = if after.is_some() { 0 } else { (offset as usize).min(kept.len()) };
        let end = (start + (limit as usize).min(self.page)).min(kept.len());
        let slice = &kept[start..end];
        let ids = Int64Array::from(slice.iter().map(|(id, _)| *id).collect::<Vec<_>>());
        let names = StringArray::from(slice.iter().map(|(_, name)| name.clone()).collect::<Vec<_>>());
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false), Field::new("name", DataType::Utf8, true)]));
        let batch = RecordBatch::try_new(schema, vec![Arc::new(ids) as ArrayRef, Arc::new(names)]).unwrap();
        let columns = vec![PageColumn { id: "id".into(), name: "id".into(), data_type: "int8".into(), nullable: false }, PageColumn { id: "name".into(), name: "name".into(), data_type: "text".into(), nullable: true }];
        Ok(Page::new(batch, columns, end < kept.len()))
    }
}

pub(in crate::app) fn plan_of() -> Plan {
    plan()
}

pub(in crate::app) fn feed_of(rows: &[(i64, Option<&str>)], page: usize) -> Box<dyn PageFeed + Send> {
    Box::new(TableFeed::new(rows, page))
}

fn plan() -> Plan {
    let column = |name: &str, kind| ColumnPlan { name: name.into(), source_name: name.into(), kind, narrow: false, trim: false, target_type: if name == "id" { "bigint".into() } else { "text".into() }, writable: true, identity: false, guard: true, boolean: BoolStyle::No };
    Plan { columns: vec![column("id", Kind::Number), column("name", Kind::Text)], key: vec![0], tolerance: 0.0 }
}

fn run_merge(source: &mut TableFeed, target: &mut TableFeed, control: &ApplyControl) -> (super::Walked, DiffStore) {
    let mut store = DiffStore::default();
    let progress = |_: &Tally| {};
    let run = Run { control, progress: &progress };
    let result = merge(
        &plan(),
        SideRead { feed: source, query: Query::new(None, "SELECT * FROM s".into()) },
        SideRead { feed: target, query: Query::new(None, "SELECT * FROM t".into()) },
        &run,
        &mut store,
    );
    (result, store)
}

fn statuses(store: &DiffStore) -> Vec<(Status, i64)> {
    store
        .rows
        .iter()
        .map(|row| {
            let cells = row.source.as_ref().or(row.target.as_ref()).unwrap();
            (row.status, cells[0].as_ref().unwrap().parse().unwrap())
        })
        .collect()
}

#[test]
fn merge_finds_every_status_across_page_boundaries() {
    // Pages of 3 rows on one side and 4 on the other, so the boundaries never line up.
    let mut source = TableFeed::new(&[(1, Some("a")), (2, Some("b")), (3, Some("c")), (5, Some("e")), (6, None), (8, Some("h")), (9, Some("i"))], 3);
    let mut target = TableFeed::new(&[(1, Some("a")), (2, Some("B")), (4, Some("d")), (5, Some("e")), (6, Some("f")), (7, Some("g")), (9, Some("i"))], 4);
    let (result, store) = run_merge(&mut source, &mut target, &ApplyControl::default());
    let (tally, snapshots) = result.unwrap();
    assert_eq!(
        (tally.same, tally.different, tally.only_source, tally.only_target, tally.source_rows, tally.target_rows),
        (3, 2, 2, 2, 7, 7)
    );
    assert!(snapshots.is_empty());
    assert_eq!(
        statuses(&store),
        [(Status::Different, 2), (Status::OnlySource, 3), (Status::OnlyTarget, 4), (Status::Different, 6), (Status::OnlyTarget, 7), (Status::OnlySource, 8)]
    );
    let different = &store.rows[0];
    assert_eq!((different.changed.clone(), different.source.clone().unwrap()[1].clone(), different.target.clone().unwrap()[1].clone()), (vec![1], Some("b".into()), Some("B".into())));
    // NULL against a value is a difference, and stays NULL in the row.
    assert_eq!(store.rows[3].source.clone().unwrap()[1], None);
    // A snapshot per side, begun and ended.
    assert_eq!(source.events, ["begin", "end"]);
    assert_eq!(target.events, ["begin", "end"]);
}

#[test]
fn merge_of_empty_and_equal_sides() {
    let (result, store) = run_merge(&mut TableFeed::new(&[], 10), &mut TableFeed::new(&[], 10), &ApplyControl::default());
    assert_eq!(result.unwrap().0, Tally::default());
    assert!(store.rows.is_empty());
    let (result, store) = run_merge(&mut TableFeed::new(&[], 10), &mut TableFeed::range(1, 5, 2), &ApplyControl::default());
    let tally = result.unwrap().0;
    assert_eq!((tally.only_target, tally.only_source, tally.target_rows), (5, 0, 5));
    assert_eq!(store.rows.len(), 5);
    let (result, store) = run_merge(&mut TableFeed::range(1, 5, 2), &mut TableFeed::new(&[], 10), &ApplyControl::default());
    assert_eq!(result.unwrap().0.only_source, 5);
    assert!(store.rows.iter().all(|row| row.status == Status::OnlySource && row.target.is_none()));
    // Equal sides over many pages: nothing is kept.
    let (result, store) = run_merge(&mut TableFeed::range(1, 5_000, 700), &mut TableFeed::range(1, 5_000, 1_100), &ApplyControl::default());
    let tally = result.unwrap().0;
    assert_eq!((tally.same, tally.differences()), (5_000, 0));
    assert!(store.rows.is_empty() && !store.truncated);
}

#[test]
fn a_side_out_of_key_order_is_an_order_mismatch_and_a_repeated_key_is_a_duplicate() {
    // 10 sorts before 9 as text, as a server that orders the key by its collation would say; as bytes of a number it does not.
    let mut source = TableFeed::new(&[(1, Some("a")), (3, Some("c")), (2, Some("b"))], 2);
    let (result, _) = run_merge(&mut source, &mut TableFeed::range(1, 3, 10), &ApplyControl::default());
    assert_eq!(result.err(), Some(CompareError::OrderMismatch(Side::Source)));
    assert_eq!(source.events, ["begin", "end"], "the snapshot is ended on a failure too");
    let mut target = TableFeed::new(&[(1, Some("a")), (2, Some("b")), (2, Some("b"))], 2);
    let (result, _) = run_merge(&mut TableFeed::range(1, 3, 10), &mut target, &ApplyControl::default());
    assert_eq!(result.err(), Some(CompareError::DuplicateKey(Side::Target, "2".into())));
    // The order is checked across a page boundary too.
    let mut source = TableFeed::new(&[(1, None), (5, None), (4, None)], 2);
    let (result, _) = run_merge(&mut source, &mut TableFeed::range(1, 3, 10), &ApplyControl::default());
    assert_eq!(result.err(), Some(CompareError::OrderMismatch(Side::Source)));
}

#[test]
fn a_cancel_stops_the_walk_between_pages_and_the_sessions_are_let_go() {
    let control = Arc::new(ApplyControl::default());
    let mut source = TableFeed::range(1, 100, 10);
    source.control = Some((3, Arc::clone(&control)));
    let mut target = TableFeed::range(1, 100, 10);
    let (result, store) = run_merge(&mut source, &mut target, &control);
    assert_eq!(result.err(), Some(CompareError::Cancelled));
    assert!(source.fetches <= 4, "stopped early: {}", source.fetches);
    assert!(store.rows.is_empty());
    assert_eq!((source.events.last(), target.events.last()), (Some(&"end"), Some(&"end")));
    // Cancelled before the first page: nothing is read.
    let control = ApplyControl::default();
    control.cancel();
    let mut source = TableFeed::range(1, 10, 10);
    let (result, _) = run_merge(&mut source, &mut TableFeed::range(1, 10, 10), &control);
    assert_eq!(result.err(), Some(CompareError::Cancelled));
    assert_eq!(source.fetches, 0);
}

#[test]
fn a_page_that_fails_ends_the_compare_with_why() {
    struct Failing;
    impl PageFeed for Failing {
        fn fetch(&mut self, _: &Query, _: u64, _: u64) -> Result<Page, ReadError> {
            Err(ReadError::Lost("connection reset".into()))
        }
    }
    let mut store = DiffStore::default();
    let progress = |_: &Tally| {};
    let control = ApplyControl::default();
    let run = Run { control: &control, progress: &progress };
    let mut source = TableFeed::range(1, 3, 10);
    let result = merge(&plan(), SideRead { feed: &mut source, query: Query::new(None, "s".into()) }, SideRead { feed: &mut Failing, query: Query::new(None, "t".into()) }, &run, &mut store);
    assert_eq!(result.err(), Some(CompareError::Read("connection reset".into())));
}

#[test]
fn the_store_says_why_it_stopped_keeping_rows() {
    use super::DiffSink;
    let row = DiffRow { status: Status::OnlySource, source: Some(vec![Some("1".into())]), target: None, changed: Vec::new() };
    // The number of rows.
    let mut store = DiffStore::with_limit(1);
    store.push(row.clone());
    store.skip();
    assert!(store.truncated && !store.cut_by_bytes());
    // The text the rows hold.
    let mut store = DiffStore::default().with_byte_cap_reached();
    assert!(!store.wants());
    store.skip();
    assert!(store.truncated && store.cut_by_bytes() && store.rows.is_empty());
}

#[test]
fn the_store_keeps_a_bounded_number_of_rows_and_counts_the_rest() {
    let mut store = DiffStore::default();
    let row = || DiffRow { status: Status::OnlySource, source: Some(vec![Some("1".into())]), target: None, changed: Vec::new() };
    for _ in 0..super::KEEP_LIMIT + 5 {
        use super::DiffSink;
        if store.wants() {
            store.push(row());
        } else {
            // The merge counts a row it was not asked to build; a sink that was handed one anyway drops it.
            store.push(row());
        }
    }
    assert_eq!(store.rows.len(), super::KEEP_LIMIT);
    assert!(store.truncated);
}

// ---- partition ------------------------------------------------------------------------------------------------

/// A folder of its own for the spill files of one test (tests of one process run at the same time).
pub(in crate::app) fn spill_parent() -> std::path::PathBuf {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    std::env::temp_dir().join(format!("tablex-partition-test-{}-{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)))
}

fn run_partition(source: &mut TableFeed, target: &mut TableFeed) -> (super::Walked, DiffStore) {
    let parent = spill_parent();
    let result = run_partition_in(&parent, source, target);
    let _ = std::fs::remove_dir_all(&parent);
    result
}

fn run_partition_in(dir: &std::path::Path, source: &mut TableFeed, target: &mut TableFeed) -> (super::Walked, DiffStore) {
    let mut store = DiffStore::default();
    let progress = |_: &Tally| {};
    let control = ApplyControl::default();
    let run = Run { control: &control, progress: &progress };
    let result = super::partition::partition_compare(
        &plan(),
        SideRead { feed: source, query: Query::new(None, "SELECT * FROM s".into()) },
        SideRead { feed: target, query: Query::new(None, "SELECT * FROM t".into()) },
        &run,
        &mut store,
        dir,
    );
    (result, store)
}

#[test]
fn partition_finds_what_merge_finds_whatever_the_order() {
    // The same data as the merge test, the source reversed: order does not matter here.
    let mut source = TableFeed::new(&[(9, Some("i")), (8, Some("h")), (6, None), (5, Some("e")), (3, Some("c")), (2, Some("b")), (1, Some("a"))], 3);
    let mut target = TableFeed::new(&[(1, Some("a")), (2, Some("B")), (4, Some("d")), (5, Some("e")), (6, Some("f")), (7, Some("g")), (9, Some("i"))], 4);
    let (result, store) = run_partition(&mut source, &mut target);
    let (tally, _) = result.unwrap();
    assert_eq!((tally.same, tally.different, tally.only_source, tally.only_target, tally.source_rows, tally.target_rows), (3, 2, 2, 2, 7, 7));
    let mut found = statuses(&store);
    found.sort_by_key(|(_, id)| *id);
    assert_eq!(found, [(Status::Different, 2), (Status::OnlySource, 3), (Status::OnlyTarget, 4), (Status::Different, 6), (Status::OnlyTarget, 7), (Status::OnlySource, 8)]);
    let two = store.rows.iter().find(|row| row.changed == [1] && row.source.as_ref().unwrap()[0].as_deref() == Some("2")).unwrap();
    assert_eq!((two.source.clone().unwrap()[1].clone(), two.target.clone().unwrap()[1].clone()), (Some("b".into()), Some("B".into())));
    let six = store.rows.iter().find(|row| row.source.as_ref().is_some_and(|cells| cells[0].as_deref() == Some("6"))).unwrap();
    assert_eq!(six.source.clone().unwrap()[1], None, "NULL survives the spill file");
    // A duplicate key is named, and the spill files are gone either way.
    // The folders of the runs that were made in this test's own folder: counted while the run is on its way and after it is over.
    let parent = spill_parent();
    let runs = |parent: &std::path::Path| std::fs::read_dir(parent.join("tablex-compare")).map(|entries| entries.flatten().filter(|entry| entry.file_name().to_string_lossy().starts_with("run-")).count());
    let (ok, _) = run_partition_in(&parent, &mut TableFeed::range(1, 3, 10), &mut TableFeed::range(1, 3, 10));
    assert!(ok.is_ok());
    assert_eq!(runs(&parent).unwrap(), 0, "a run takes its folder with it when it ends");
    let (result, _) = run_partition_in(&parent, &mut TableFeed::new(&[(1, None), (1, None)], 10), &mut TableFeed::range(1, 3, 10));
    assert_eq!(result.err(), Some(CompareError::DuplicateKey(Side::Source, "1".into())));
    assert_eq!(runs(&parent).unwrap(), 0, "and when it fails");
    let _ = std::fs::remove_dir_all(&parent);
}

// ---- script ---------------------------------------------------------------------------------------------------

fn target_of(kind: ConnectionKind, table: &str) -> ScriptTarget {
    let sql = super::super::super::results::copy::SqlTarget { dialect: crate::sql_table::SqlDialect::for_kind(kind), binary: crate::sql_table::BinaryLiteral::for_kind(kind) };
    ScriptTarget { sql, table: crate::sql_table::qualified_table(sql.dialect, None, table).unwrap(), kind }
}

fn cells(id: &str, name: Option<&str>) -> Vec<Option<String>> {
    vec![Some(id.to_owned()), name.map(str::to_owned)]
}

fn rows() -> Vec<DiffRow> {
    vec![
        DiffRow { status: Status::OnlyTarget, source: None, target: Some(cells("1", Some("gone"))), changed: Vec::new() },
        DiffRow { status: Status::Different, source: Some(cells("2", Some("it's"))), target: Some(cells("2", None)), changed: vec![1] },
        DiffRow { status: Status::OnlySource, source: Some(cells("3", Some("a\\b"))), target: None, changed: Vec::new() },
        DiffRow { status: Status::OnlySource, source: Some(cells("4", None)), target: None, changed: Vec::new() },
        DiffRow { status: Status::OnlyTarget, source: None, target: Some(cells("5", Some("x"))), changed: Vec::new() },
    ]
}

#[test]
fn a_clickhouse_target_changes_rows_with_mutations_and_inserts_with_a_plain_insert() {
    let options = ScriptOptions { guard_updates: true };
    let (text, counts) = script_text(&plan(), &target_of(ConnectionKind::Clickhouse, "t"), options, rows().iter()).unwrap();
    assert!(text.contains("ALTER TABLE `t` DELETE WHERE `id` = 1;") && text.contains("ALTER TABLE `t` DELETE WHERE `id` = 5;"), "{text}");
    assert!(text.contains("ALTER TABLE `t` UPDATE `name` = 'it''s' WHERE `id` = 2 AND `name` IS NULL;"), "{text}");
    assert!(text.contains("INSERT INTO `t` (`id`, `name`) VALUES") && !text.contains("DELETE FROM") && !text.starts_with("UPDATE"), "{text}");
    assert_eq!((counts.deletes, counts.updates, counts.inserts), (2, 1, 2));
}

#[test]
fn the_sections_of_several_writers_are_written_in_an_order_the_caller_chooses() {
    use super::script::ScriptWriter;
    let options = ScriptOptions { guard_updates: false };
    let (plan, one, two) = (plan(), target_of(ConnectionKind::Postgres, "one"), target_of(ConnectionKind::Postgres, "two"));
    let parent = spill_parent();
    let (spill_one, spill_two) = (super::spill::Spill::create(&parent).unwrap(), super::spill::Spill::create(&parent).unwrap());
    let mut parts = Vec::new();
    for (target, spill) in [(&one, &spill_one), (&two, &spill_two)] {
        let mut writer = ScriptWriter::new(&plan, target, options, Some(spill)).unwrap().with_section_memory(1);
        for row in rows() {
            writer.add(&row).unwrap();
        }
        parts.push(writer.into_parts().unwrap());
    }
    // Every table's deletes (the second first), then every table's inserts (the first first).
    let mut lines: Vec<String> = Vec::new();
    let mut emit = |statement: &super::script::Statement| {
        lines.push(statement.sql.lines().next().unwrap_or_default().to_owned());
        Ok(())
    };
    parts[1].write_deletes(&spill_two, &mut emit).unwrap();
    parts[0].write_deletes(&spill_one, &mut emit).unwrap();
    parts[0].write_inserts(&spill_one, &mut emit).unwrap();
    parts[1].write_inserts(&spill_two, &mut emit).unwrap();
    assert_eq!(
        lines,
        ["DELETE FROM \"two\" WHERE \"id\" = 1", "DELETE FROM \"two\" WHERE \"id\" = 5", "DELETE FROM \"one\" WHERE \"id\" = 1", "DELETE FROM \"one\" WHERE \"id\" = 5", "INSERT INTO \"one\" (\"id\", \"name\") VALUES", "INSERT INTO \"two\" (\"id\", \"name\") VALUES"]
    );
    assert_eq!((parts[0].counts.deletes, parts[0].counts.inserts), (2, 2));
    drop((spill_one, spill_two));
    let _ = std::fs::remove_dir_all(&parent);
}

#[test]
fn the_script_is_written_in_the_dialect_of_the_target() {
    let options = ScriptOptions { guard_updates: false };
    let (text, counts) = script_text(&plan(), &target_of(ConnectionKind::Postgres, "t"), options, rows().iter()).unwrap();
    assert_eq!(
        text,
        "DELETE FROM \"t\" WHERE \"id\" = 1;\n\
         DELETE FROM \"t\" WHERE \"id\" = 5;\n\
         UPDATE \"t\" SET \"name\" = 'it''s' WHERE \"id\" = 2;\n\
         INSERT INTO \"t\" (\"id\", \"name\") VALUES\n  (3, 'a\\b'),\n  (4, NULL);\n"
    );
    assert_eq!((counts.deletes, counts.updates, counts.inserts, counts.statements, counts.skipped), (2, 1, 2, 4, 0));
    // MySQL quotes with backticks and escapes the backslash; SQLite and SQL Server quote names with double quotes.
    let (mysql, _) = script_text(&plan(), &target_of(ConnectionKind::Mysql, "t"), options, rows().iter()).unwrap();
    assert!(mysql.contains("DELETE FROM `t` WHERE `id` = 1;") && mysql.contains("(3, 'a\\\\b')"), "{mysql}");
    let (sqlite, _) = script_text(&plan(), &target_of(ConnectionKind::Sqlite, "t"), options, rows().iter()).unwrap();
    assert!(sqlite.contains("UPDATE \"t\" SET \"name\" = 'it''s' WHERE \"id\" = 2;") && sqlite.contains("(3, 'a\\b')"), "{sqlite}");
    let (mssql, _) = script_text(&plan(), &target_of(ConnectionKind::Mssql, "t"), options, rows().iter()).unwrap();
    assert!(mssql.contains("INSERT INTO \"t\" (\"id\", \"name\") VALUES"), "{mssql}");
    let (duck, _) = script_text(&plan(), &target_of(ConnectionKind::Duckdb, "t"), options, rows().iter()).unwrap();
    assert!(duck.contains("DELETE FROM \"t\" WHERE \"id\" = 5;"), "{duck}");
}

#[test]
fn an_update_can_guard_on_the_old_values_and_skips_columns_it_may_not_write() {
    let guarded = ScriptOptions { guard_updates: true };
    let (text, _) = script_text(&plan(), &target_of(ConnectionKind::Postgres, "t"), guarded, rows().iter().filter(|row| row.status == Status::Different)).unwrap();
    assert_eq!(text, "UPDATE \"t\" SET \"name\" = 'it''s' WHERE \"id\" = 2 AND \"name\" IS NULL;\n");
    let old = DiffRow { status: Status::Different, source: Some(cells("2", Some("new"))), target: Some(cells("2", Some("old"))), changed: vec![1] };
    let (text, _) = script_text(&plan(), &target_of(ConnectionKind::Postgres, "t"), guarded, std::iter::once(&old)).unwrap();
    assert!(text.ends_with("WHERE \"id\" = 2 AND \"name\" = 'old';\n"), "{text}");
    // A generated column is compared but never written: a row that differs only there has no statement.
    let mut generated = plan();
    generated.columns[1].writable = false;
    let (text, counts) = script_text(&generated, &target_of(ConnectionKind::Postgres, "t"), guarded, std::iter::once(&old)).unwrap();
    assert_eq!((text.as_str(), counts.skipped, counts.updates), ("", 1, 0));
    let insert = DiffRow { status: Status::OnlySource, source: Some(cells("7", Some("x"))), target: None, changed: Vec::new() };
    let (text, _) = script_text(&generated, &target_of(ConnectionKind::Postgres, "t"), guarded, std::iter::once(&insert)).unwrap();
    assert_eq!(text, "INSERT INTO \"t\" (\"id\") VALUES\n  (7);\n");
}

#[test]
fn inserts_are_batched_and_a_big_batch_is_split() {
    let many: Vec<DiffRow> = (0..1_201).map(|id| DiffRow { status: Status::OnlySource, source: Some(cells(&id.to_string(), Some("x"))), target: None, changed: Vec::new() }).collect();
    let (text, counts) = script_text(&plan(), &target_of(ConnectionKind::Postgres, "t"), ScriptOptions { guard_updates: false }, many.iter()).unwrap();
    assert_eq!((counts.inserts, counts.statements), (1_201, 3));
    assert_eq!(text.matches("INSERT INTO").count(), 3);
}

#[test]
fn merge_pages_by_key_with_the_statement_of_the_reader_and_reads_each_row_once() {
    use super::super::read::{side_query, TableInfo};
    use crate::app::data_transfer::Namespace;
    let column = |name: &str, data_type: &str, primary_key: bool| engine_driver_api::sql::TableColumn { name: name.into(), data_type: data_type.into(), nullable: !primary_key, primary_key, ..Default::default() };
    let info = TableInfo { columns: vec![column("id", "bigint", true), column("name", "text", false)], key: vec!["id".into()], unique: vec![], no_rollback: None, parents: vec![] };
    let ns = Namespace { connection: "c".into(), database: "d".into(), schema: "public".into() };
    let query = side_query(ConnectionKind::Postgres, crate::sql_table::SqlDialect::POSTGRES, &ns, "t", &info, &["id", "name"], &["id"]).unwrap();
    assert!(query.keyset.is_some());
    // 4,100 rows in pages of 700: every page after the first starts after the last key of the one before.
    let rows: Vec<(i64, Option<String>)> = (1..=4_100).map(|id| (id, Some(format!("n{id}")))).collect();
    let mut source = TableFeed { rows: rows.clone(), page: 700, fetches: 0, control: None, events: Vec::new() };
    let mut changed = rows;
    changed[1_999].1 = Some("changed".into());
    changed.remove(3_000);
    let mut target = TableFeed { rows: changed, page: 900, fetches: 0, control: None, events: Vec::new() };
    let mut store = DiffStore::default();
    let control = ApplyControl::default();
    let progress = |_: &Tally| {};
    let run = Run { control: &control, progress: &progress };
    let (tally, _) = merge(&plan(), SideRead { feed: &mut source, query: query.clone() }, SideRead { feed: &mut target, query }, &run, &mut store).unwrap();
    assert_eq!((tally.same, tally.different, tally.only_source, tally.only_target, tally.source_rows, tally.target_rows), (4_098, 1, 1, 0, 4_100, 4_099));
    assert_eq!(statuses(&store), [(Status::Different, 2_000), (Status::OnlySource, 3_001)]);
}

#[test]
fn sql_server_inserts_into_an_identity_column_are_wrapped_in_identity_insert_and_no_other_dialect_is() {
    let options = ScriptOptions { guard_updates: false };
    let mut identity = plan();
    identity.columns[0].identity = true;
    let insert = |id: &str| DiffRow { status: Status::OnlySource, source: Some(cells(id, Some("x"))), target: None, changed: Vec::new() };
    let (text, counts) = script_text(&identity, &target_of(ConnectionKind::Mssql, "t"), options, [insert("1"), insert("2")].iter()).unwrap();
    assert_eq!(text, "SET IDENTITY_INSERT \"t\" ON;\nINSERT INTO \"t\" (\"id\", \"name\") VALUES\n  (1, 'x'),\n  (2, 'x');\nSET IDENTITY_INSERT \"t\" OFF;\n");
    assert_eq!((counts.inserts, counts.statements), (2, 1), "the switches are not rows or statements of the compare");
    // Updates and deletes are not wrapped; a table without an identity column, and any other server, are not either.
    let (text, _) = script_text(&identity, &target_of(ConnectionKind::Mssql, "t"), options, rows().iter().filter(|row| row.status != Status::OnlySource)).unwrap();
    assert!(!text.contains("IDENTITY_INSERT"), "{text}");
    let (text, _) = script_text(&plan(), &target_of(ConnectionKind::Mssql, "t"), options, [insert("1")].iter()).unwrap();
    assert!(!text.contains("IDENTITY_INSERT"), "{text}");
    let (text, _) = script_text(&identity, &target_of(ConnectionKind::Postgres, "t"), options, [insert("1")].iter()).unwrap();
    assert!(!text.contains("IDENTITY_INSERT"), "{text}");
    // A batch split in two is switched on and off for each statement.
    let many: Vec<DiffRow> = (0..501).map(|id| insert(&id.to_string())).collect();
    let (text, _) = script_text(&identity, &target_of(ConnectionKind::Mssql, "t"), options, many.iter()).unwrap();
    assert_eq!((text.matches("IDENTITY_INSERT \"t\" ON").count(), text.matches("IDENTITY_INSERT \"t\" OFF").count()), (2, 2));
}

#[test]
fn counted_texts_of_the_script_and_the_review_are_singular_for_one_and_have_no_ending_in_vietnamese() {
    use crate::i18n::{self, Locale};
    let s = |n: u64| i18n::inflect(n, "", "s");
    for (n, text) in [(1u64, "1 delete, 1 update, 1 insert, 0 skipped"), (2, "2 deletes, 2 updates, 2 inserts, 0 skipped")] {
        assert_eq!(t!("data_compare.script_counts", deletes = n, d = s(n), updates = n, u = s(n), inserts = n, i = s(n), skipped = 0), text);
        assert_eq!(t!("data_compare.title_sync_rows", table = "t", deletes = n, d = s(n), updates = n, u = s(n), inserts = n, i = s(n)), format!("Write rows to t: {}", &text[..text.rfind(", ").unwrap()]));
    }
    assert_eq!(t!("data_compare.too_many", limit = 1, s = s(1)), "Execute handles at most 1 row. Save the script and run it as a file.");
    assert_eq!(t!("data_compare.too_many", limit = 50_000, s = s(50_000)), "Execute handles at most 50000 rows. Save the script and run it as a file.");
    i18n::set(Locale::Vi);
    assert_eq!(t!("data_compare.script_counts", deletes = 1, d = s(1), updates = 2, u = s(2), inserts = 3, i = s(3), skipped = 0), "xoá 1, cập nhật 2, thêm 3, bỏ qua 0");
    i18n::set(Locale::En);
}

#[test]
fn rows_are_planned_in_one_transaction_on_every_dialect_that_can_compare_including_mysql_and_mariadb() {
    use crate::sql_ddl::{dialect_for, plan, Change, TableId};
    let change = Change::SyncRows { table: TableId { schema: None, name: "t".into() }, statements: vec!["DELETE FROM t WHERE id = 1".into(), "INSERT INTO t (id) VALUES (2)".into()], expected: vec![1, 1], deletes: 1, updates: 0, inserts: 1, overrides_identity: false, no_rollback: None };
    for kind in [ConnectionKind::Postgres, ConnectionKind::Mysql, ConnectionKind::Mariadb, ConnectionKind::Sqlite, ConnectionKind::Mssql, ConnectionKind::Duckdb] {
        let dialect = dialect_for(kind).unwrap();
        let planned = plan(dialect, std::slice::from_ref(&change));
        assert!(planned.executable() && planned.transactional, "{}", dialect.label());
        assert_eq!(planned.steps().iter().map(|step| step.sql.as_str()).collect::<Vec<_>>(), ["DELETE FROM t WHERE id = 1", "INSERT INTO t (id) VALUES (2)"]);
    }
    // A change-set of structure only keeps the dialect's own rule: MySQL does not roll DDL back.
    let ddl = Change::DropTable { table: TableId { schema: None, name: "t".into() }, cascade: false };
    assert!(!plan(dialect_for(ConnectionKind::Mysql).unwrap(), &[ddl]).transactional);
}

// ---- the order of the statements, guards, identity, booleans, counts, spill files ----------------------------------

fn column_of(name: &str, kind: Kind, target_type: &str) -> engine_driver_api::sql::TableColumn {
    let _ = kind;
    engine_driver_api::sql::TableColumn { name: name.into(), data_type: target_type.into(), nullable: true, ..Default::default() }
}

#[test]
fn every_delete_comes_before_every_update_and_every_update_before_every_insert_whatever_the_order_the_rows_arrive_in() {
    // An insert may take a unique value a row that is deleted or updated later in key order has now.
    let arriving = [
        DiffRow { status: Status::OnlySource, source: Some(cells("1", Some("a@x"))), target: None, changed: Vec::new() },
        DiffRow { status: Status::Different, source: Some(cells("2", Some("b@x"))), target: Some(cells("2", Some("c@x"))), changed: vec![1] },
        DiffRow { status: Status::OnlySource, source: Some(cells("3", Some("c@x"))), target: None, changed: Vec::new() },
        DiffRow { status: Status::OnlyTarget, source: None, target: Some(cells("5", Some("a@x"))), changed: Vec::new() },
        DiffRow { status: Status::Different, source: Some(cells("6", Some("z"))), target: Some(cells("6", Some("y"))), changed: vec![1] },
    ];
    let (statements, counts) = super::script::script_statements(&plan(), &target_of(ConnectionKind::Postgres, "t"), ScriptOptions { guard_updates: false }, arriving.iter()).unwrap();
    let kinds: Vec<&str> = statements.iter().map(|statement| statement.sql.split(' ').next().unwrap()).collect();
    assert_eq!(kinds, ["DELETE", "UPDATE", "UPDATE", "INSERT"]);
    assert_eq!(statements.iter().map(|statement| statement.rows).collect::<Vec<_>>(), [1, 1, 1, 2], "each statement says how many rows it must change");
    assert_eq!((counts.deletes, counts.updates, counts.inserts, counts.statements), (1, 2, 2, 4));
    // The same when the sections are too big for memory and wait in files.
    let parent = spill_parent();
    let spill = super::spill::Spill::create(&parent).unwrap();
    let (script_plan, script_target) = (plan(), target_of(ConnectionKind::Postgres, "t"));
    let mut writer = super::script::ScriptWriter::new(&script_plan, &script_target, ScriptOptions { guard_updates: false }, Some(&spill)).unwrap().with_section_memory(1);
    for row in &arriving {
        writer.add(row).unwrap();
    }
    let mut again = Vec::new();
    writer.finish(&mut |statement| {
        again.push(statement.clone());
        Ok(())
    })
    .unwrap();
    assert_eq!(again, statements);
    assert!(spill.path("deletes").exists() && spill.path("updates").exists() && spill.path("inserts").exists(), "the sections went to files");
    drop(spill);
    let _ = std::fs::remove_dir_all(&parent);
}

#[test]
fn an_update_never_asks_for_the_old_value_of_a_column_that_cannot_be_compared_through_a_literal() {
    let target = |types: &[(&str, &str)]| -> Vec<engine_driver_api::sql::TableColumn> {
        std::iter::once(column_of("id", Kind::Number, "bigint")).chain(types.iter().map(|(name, data_type)| column_of(name, Kind::Text, data_type))).collect()
    };
    let guarded = |kind: ConnectionKind, data_type: &str| -> bool {
        let source = target(&[("v", data_type)]);
        let mapping = super::build_mapping(kind, &source, kind, &source, &["id".to_owned()], &Default::default(), 0.0).unwrap();
        mapping.plan.columns[1].guard
    };
    // A float read as text is not the float that is stored; JSON, XML and geometry have no equality (or a different one in a literal);
    // SQL Server's `text` cannot be compared.
    for (kind, data_type) in [
        (ConnectionKind::Postgres, "real"),
        (ConnectionKind::Postgres, "double precision"),
        (ConnectionKind::Postgres, "json"),
        (ConnectionKind::Postgres, "jsonb"),
        (ConnectionKind::Postgres, "xml"),
        (ConnectionKind::Postgres, "point"),
        (ConnectionKind::Postgres, "integer[]"),
        (ConnectionKind::Mysql, "float"),
        (ConnectionKind::Mysql, "json"),
        (ConnectionKind::Mssql, "ntext"),
        (ConnectionKind::Mssql, "text"),
        (ConnectionKind::Mssql, "image"),
    ] {
        assert!(!guarded(kind, data_type), "{kind:?} {data_type}");
    }
    for (kind, data_type) in [
        (ConnectionKind::Postgres, "text"),
        (ConnectionKind::Postgres, "numeric(10,2)"),
        (ConnectionKind::Postgres, "timestamp with time zone"),
        (ConnectionKind::Mysql, "varchar(20)"),
        (ConnectionKind::Mysql, "text"),
        (ConnectionKind::Mysql, "decimal(10,2)"),
        (ConnectionKind::Mssql, "nvarchar(20)"),
        (ConnectionKind::Sqlite, "TEXT"),
    ] {
        assert!(guarded(kind, data_type), "{kind:?} {data_type}");
    }
    // The script leaves such a column out of the guard and keeps the others.
    let mut plan = plan();
    plan.columns.push(ColumnPlan { name: "ratio".into(), source_name: "ratio".into(), kind: Kind::Float, narrow: true, trim: false, target_type: "real".into(), writable: true, identity: false, guard: false, boolean: BoolStyle::No });
    let row = DiffRow { status: Status::Different, source: Some(vec![Some("2".into()), Some("new".into()), Some("0.1".into())]), target: Some(vec![Some("2".into()), Some("old".into()), Some("0.2".into())]), changed: vec![1, 2] };
    let (text, _) = script_text(&plan, &target_of(ConnectionKind::Postgres, "t"), ScriptOptions { guard_updates: true }, std::iter::once(&row)).unwrap();
    assert_eq!(text, "UPDATE \"t\" SET \"name\" = 'new', \"ratio\" = 0.1 WHERE \"id\" = 2 AND \"name\" = 'old';\n");
}

#[test]
fn a_postgres_identity_column_is_written_with_overriding_system_value_and_never_updated() {
    let columns = |default: Option<&str>| {
        let mut id = engine_driver_api::sql::TableColumn { name: "id".into(), data_type: "integer".into(), primary_key: true, auto_increment: Some(true), default_expression: default.map(str::to_owned), ..Default::default() };
        id.nullable = false;
        vec![id, column_of("name", Kind::Text, "text")]
    };
    let mapping = |default| super::build_mapping(ConnectionKind::Postgres, &columns(default), ConnectionKind::Postgres, &columns(default), &["id".to_owned()], &Default::default(), 0.0).unwrap().plan;
    // An identity column has no default of its own; a serial has `nextval`.
    let identity = mapping(None);
    assert!(identity.columns[0].identity && !mapping(Some("nextval('t_id_seq'::regclass)")).columns[0].identity);
    let insert = DiffRow { status: Status::OnlySource, source: Some(cells("7", Some("x"))), target: None, changed: Vec::new() };
    let (text, counts) = script_text(&identity, &target_of(ConnectionKind::Postgres, "t"), ScriptOptions { guard_updates: false }, std::iter::once(&insert)).unwrap();
    assert_eq!(text, "INSERT INTO \"t\" (\"id\", \"name\") OVERRIDING SYSTEM VALUE VALUES\n  (7, 'x');\n");
    assert!(counts.overrides_identity, "the review says the sequence is not advanced");
    // An identity column that differs is not part of the update (it cannot be set); a serial's is written as it is.
    let mut plan = identity.clone();
    plan.columns[1].identity = true;
    let both = DiffRow { status: Status::Different, source: Some(cells("7", Some("y"))), target: Some(cells("7", Some("x"))), changed: vec![1] };
    let (text, counts) = script_text(&plan, &target_of(ConnectionKind::Postgres, "t"), ScriptOptions { guard_updates: false }, std::iter::once(&both)).unwrap();
    assert_eq!((text.as_str(), counts.skipped), ("", 1));
    let (text, counts) = script_text(&mapping(Some("nextval('s')")), &target_of(ConnectionKind::Postgres, "t"), ScriptOptions { guard_updates: false }, std::iter::once(&insert)).unwrap();
    assert_eq!(text, "INSERT INTO \"t\" (\"id\", \"name\") VALUES\n  (7, 'x');\n");
    assert!(!counts.overrides_identity);
    // Another server keeps its own rule: no clause on MySQL.
    let (text, _) = script_text(&identity, &target_of(ConnectionKind::Mysql, "t"), ScriptOptions { guard_updates: false }, std::iter::once(&insert)).unwrap();
    assert!(!text.contains("OVERRIDING"), "{text}");
}

#[test]
fn a_boolean_is_written_as_the_target_takes_it_whatever_the_source_called_it() {
    let boolean = |kind: ConnectionKind, data_type: &str| {
        let columns = vec![column_of("id", Kind::Number, "bigint"), column_of("flag", Kind::Number, data_type)];
        super::build_mapping(kind, &columns, kind, &columns, &["id".to_owned()], &Default::default(), 0.0).unwrap().plan
    };
    let row = |value: &str| DiffRow { status: Status::OnlySource, source: Some(vec![Some("1".into()), Some(value.into())]), target: None, changed: Vec::new() };
    let write = |kind, data_type: &str, value: &str| script_text(&boolean(kind, data_type), &target_of(kind, "t"), ScriptOptions { guard_updates: false }, std::iter::once(&row(value))).unwrap().0;
    // MySQL's `tinyint(1)` sends 1 and 0; a PostgreSQL boolean refuses a number.
    assert!(write(ConnectionKind::Postgres, "boolean", "1").contains("(1, TRUE)"));
    assert!(write(ConnectionKind::Postgres, "boolean", "0").contains("(1, FALSE)"));
    assert!(write(ConnectionKind::Postgres, "boolean", "true").contains("(1, TRUE)"));
    assert!(write(ConnectionKind::Duckdb, "BOOLEAN", "f").contains("(1, FALSE)"));
    // PostgreSQL sends `true` and `false`; MySQL's and SQL Server's flags take numbers.
    assert!(write(ConnectionKind::Mysql, "tinyint(1)", "true").contains("(1, 1)"));
    assert!(write(ConnectionKind::Mysql, "tinyint(1)", "false").contains("(1, 0)"));
    assert!(write(ConnectionKind::Mssql, "bit", "true").contains("(1, 1)"));
    assert!(write(ConnectionKind::Mysql, "int", "true").contains("(1, 1)"));
    // A text column keeps the text it was given.
    assert!(write(ConnectionKind::Postgres, "text", "true").contains("(1, 'true')"));
    assert!(write(ConnectionKind::Postgres, "text", "1").contains("(1, '1')"));
    // An integer column keeps its numbers.
    assert!(write(ConnectionKind::Postgres, "integer", "7").contains("(1, 7)"));
}

#[test]
fn a_sync_in_which_a_statement_changes_another_number_of_rows_is_rolled_back_whole_and_says_which() {
    use crate::sql_ddl::apply::{apply, StatementRunner};
    use crate::sql_ddl::{dialect_for, plan as plan_changes, Change, TableId};
    /// A server that changes the rows it is told to and no others.
    struct Counting {
        changed: Vec<Option<u64>>,
        ran: Vec<String>,
    }
    impl StatementRunner for Counting {
        fn run(&mut self, sql: &str) -> Result<(), String> {
            self.ran.push(sql.to_owned());
            Ok(())
        }

        fn run_counted(&mut self, sql: &str) -> Result<Option<u64>, String> {
            self.ran.push(sql.to_owned());
            Ok(self.changed.remove(0))
        }
    }
    let change = |count: usize| Change::SyncRows {
        table: TableId { schema: None, name: "t".into() },
        statements: (0..count).map(|at| if at == 0 { "UPDATE t SET a = 1 WHERE id = 1 AND a = 0".to_owned() } else { format!("DELETE FROM t WHERE id = {at}") }).collect(),
        expected: vec![1; count],
        deletes: count as u64 - 1,
        updates: 1,
        inserts: 0,
        overrides_identity: false,
        no_rollback: None,
    };
    for kind in [ConnectionKind::Postgres, ConnectionKind::Mysql, ConnectionKind::Mariadb, ConnectionKind::Sqlite, ConnectionKind::Mssql, ConnectionKind::Duckdb] {
        let planned = plan_changes(dialect_for(kind).unwrap(), &[change(4)]);
        // The update found nothing (someone changed the row), the next delete found its row, the third two rows, the last none.
        let mut server = Counting { changed: vec![Some(0), Some(1), Some(2), Some(0)], ran: Vec::new() };
        let outcome = apply(&planned, &mut server);
        assert!(!outcome.succeeded(), "{kind:?}: a stale row fails the whole sync");
        assert!(outcome.transactional && outcome.rolled_back && outcome.applied.is_empty(), "{kind:?}: nothing stays applied");
        assert_eq!(outcome.short.iter().map(|short| (short.step, short.expected, short.changed)).collect::<Vec<_>>(), [(0, 1, 0), (2, 1, 2), (3, 1, 0)]);
        assert_eq!(server.ran.last().map(String::as_str), Some(planned.rollback), "{kind:?}");
        assert!(!server.ran.iter().any(|sql| sql == "COMMIT"));
        let report = outcome.report(&planned.steps());
        assert!(
            report.starts_with("3 statements changed a different number of rows than they should have")
                && report.contains("The transaction was rolled back: nothing was written, the target is as it was.")
                && report.contains("1. changed 0 of 1 row: UPDATE t SET a = 1")
                && report.contains("3. changed 2 of 1 row: DELETE FROM t WHERE id = 2")
                && report.contains("Compare again."),
            "{kind:?} {report}"
        );
    }
    // One stale statement, said in the singular.
    let planned = plan_changes(dialect_for(ConnectionKind::Postgres).unwrap(), &[change(2)]);
    let outcome = apply(&planned, &mut Counting { changed: vec![Some(1), Some(0)], ran: Vec::new() });
    assert!(outcome.report(&planned.steps()).starts_with("1 statement changed a different number of rows than it should have"));
    // After the fifth stale statement it stops looking: a script of thousands does not run to its end to say it is stale.
    let planned = plan_changes(dialect_for(ConnectionKind::Postgres).unwrap(), &[change(9)]);
    let mut server = Counting { changed: vec![Some(0); 9], ran: Vec::new() };
    let outcome = apply(&planned, &mut server);
    assert_eq!((outcome.short.len(), server.changed.len()), (5, 4));
    // Every row written, or a server that does not say: a plain success that commits.
    for changed in [vec![Some(1), Some(1), Some(1), Some(1)], vec![None, None, None, None]] {
        let planned = plan_changes(dialect_for(ConnectionKind::Postgres).unwrap(), &[change(4)]);
        let mut server = Counting { changed, ran: Vec::new() };
        let outcome = apply(&planned, &mut server);
        assert!(outcome.succeeded() && outcome.short.is_empty());
        assert_eq!(outcome.report(&planned.steps()), "Applied 4 statements.");
        assert_eq!(server.ran.last().map(String::as_str), Some("COMMIT"));
    }
}

#[test]
fn a_cancel_on_the_ui_thread_is_a_cancel_on_another_one() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let control = Arc::new(ApplyControl::default());
    let reached = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&reached);
    // The driver's cancel is a round trip: this one takes a while.
    control.register(Arc::new(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        flag.store(true, Ordering::SeqCst);
    }))
    .unwrap();
    let begun = std::time::Instant::now();
    super::super::run::cancel_off_thread(Arc::clone(&control));
    assert!(begun.elapsed() < std::time::Duration::from_millis(100), "the caller is not held up by the round trip");
    let waited = std::time::Instant::now();
    while !control.is_cancelled() && waited.elapsed() < std::time::Duration::from_millis(100) {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(control.is_cancelled(), "the flag is set at once, the statement is cancelled after the round trip");
    assert!(!reached.load(Ordering::SeqCst), "the round trip is still going");
    let waited = std::time::Instant::now();
    while !reached.load(Ordering::SeqCst) && waited.elapsed() < std::time::Duration::from_secs(5) {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(reached.load(Ordering::SeqCst));
}

#[test]
fn spill_files_are_private_and_what_a_crashed_run_left_is_cleaned_up_by_the_next() {
    use super::spill::Spill;
    let parent = std::env::temp_dir().join(format!("tablex-spill-test-{}", std::process::id()));
    std::fs::create_dir_all(&parent).unwrap();
    // A run that crashed: its folder is there, nobody holds its lock, and the lock is old.
    let root = parent.join("tablex-compare");
    let stale = root.join("run-1-1");
    std::fs::create_dir_all(&stale).unwrap();
    let lock = std::fs::File::create(stale.join(".lock")).unwrap();
    lock.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600)).unwrap();
    drop(lock);
    std::fs::write(stale.join("s-0"), b"rows").unwrap();
    // A run that has just made its folder and not yet locked it: a sweep that lists the folder now must leave it.
    let starting = root.join("run-2-2");
    std::fs::create_dir_all(&starting).unwrap();
    std::fs::write(starting.join(".lock"), b"").unwrap();
    // What is not a run folder is not touched.
    let other = root.join("keep-me");
    std::fs::create_dir_all(&other).unwrap();
    let first = Spill::create(&parent).unwrap();
    assert!(!stale.exists(), "the folder of the dead run is removed");
    assert!(starting.exists(), "a folder whose lock is a moment old is a run that is starting, not a dead one");
    assert!(other.exists());
    // A run that is alive keeps its folder: the next one finds the lock taken.
    let second = Spill::create(&parent).unwrap();
    assert!(first.dir().exists() && second.dir().exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        first.create_file("s-0").unwrap();
        assert_eq!((mode(&root), mode(first.dir()), mode(&first.path("s-0"))), (0o700, 0o700, 0o600), "only the user can enter the folder or read a file");
    }
    let dir = first.dir().to_owned();
    drop(first);
    assert!(!dir.exists(), "a run takes its folder with it");
    drop(second);
    let _ = std::fs::remove_dir_all(&parent);
}

#[cfg(unix)]
#[test]
fn a_root_that_is_a_link_is_never_written_to_or_swept() {
    use super::spill::{sweep_stale, Spill};
    // Another user of a shared temp folder made `tablex-compare` a link into somewhere of the victim's.
    let base = std::env::temp_dir().join(format!("tablex-spill-link-{}", std::process::id()));
    let (parent, victim) = (base.join("shared"), base.join("victim"));
    std::fs::create_dir_all(&parent).unwrap();
    std::fs::create_dir_all(victim.join("run-1-1")).unwrap();
    std::fs::write(victim.join("run-1-1").join("precious"), b"mine").unwrap();
    std::os::unix::fs::symlink(&victim, parent.join("tablex-compare")).unwrap();
    assert!(Spill::create(&parent).is_err(), "a link is not a folder of the user's own");
    // The folder above the root is looked at too: a link in its place is refused, nothing is made behind it.
    let linked_parent = base.join("linked");
    std::os::unix::fs::symlink(&victim, &linked_parent).unwrap();
    assert!(Spill::create(&linked_parent).is_err(), "a parent that is a link is not a folder of the user's own");
    sweep_stale(&linked_parent);
    assert_eq!(std::fs::read_dir(&victim).unwrap().count(), 1, "nothing was made behind the linked parent");
    sweep_stale(&parent);
    assert!(victim.join("run-1-1").join("precious").exists(), "nothing behind the link was removed");
    assert_eq!(std::fs::read_dir(&victim).unwrap().count(), 1, "and nothing was made there");
    // A run folder that is itself a link is left alone by the sweep of a real root.
    std::fs::remove_file(parent.join("tablex-compare")).unwrap();
    let real = Spill::create(&parent).unwrap();
    let root = real.dir().parent().unwrap().to_owned();
    std::os::unix::fs::symlink(&victim, root.join("run-9-9")).unwrap();
    drop(Spill::create(&parent).unwrap());
    assert!(victim.join("run-1-1").join("precious").exists(), "a link named run-… was not followed");
    drop(real);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn a_folder_whose_lock_is_held_is_never_removed_however_old_it_is() {
    use super::spill::Spill;
    let parent = spill_parent();
    let live = Spill::create(&parent).unwrap();
    // The lock of a live run is old, and held: it stays however old.
    std::fs::File::options().write(true).open(live.path(".lock")).unwrap().set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(7200)).unwrap();
    let other = Spill::create(&parent).unwrap();
    assert!(live.dir().exists() && other.dir().exists(), "a folder whose lock is held is a live run");
    drop((other, live));
    let _ = std::fs::remove_dir_all(&parent);
}

#[test]
fn a_key_that_is_not_known_to_be_unique_is_read_by_offset_so_a_repeated_key_is_found_at_the_edge_of_a_page() {
    use super::super::read::{side_query, TableInfo};
    use crate::app::data_transfer::Namespace;
    let column = |name: &str, data_type: &str| engine_driver_api::sql::TableColumn { name: name.into(), data_type: data_type.into(), nullable: true, ..Default::default() };
    // `name` is a typed key the reader could page by, if it were unique: it is not, no constraint holds it.
    let info = TableInfo { columns: vec![column("id", "bigint"), column("name", "varchar(20)")], key: vec!["id".into()], unique: vec![], no_rollback: None, parents: vec![] };
    let ns = Namespace { connection: "c".into(), database: "d".into(), schema: "public".into() };
    // A key that holds the primary key is unique, whatever else is in it.
    let query = side_query(ConnectionKind::Postgres, crate::sql_table::SqlDialect::POSTGRES, &ns, "t", &info, &["id", "name"], &["id", "name"]).unwrap();
    assert!(query.keyset.is_some(), "{query:?}");
    let key_name = side_query(ConnectionKind::Postgres, crate::sql_table::SqlDialect::POSTGRES, &ns, "t", &info, &["id", "name"], &["name"]).unwrap();
    assert!(key_name.keyset.is_none() && key_name.sql.ends_with("ORDER BY \"name\""), "{key_name:?}");
    // Two rows with the key 2, one on each side of the edge of a page of two: the walk names it.
    let mut source = TableFeed::new(&[(1, Some("a")), (2, Some("b")), (2, Some("c")), (3, Some("d"))], 2);
    let mut target = TableFeed::range(1, 3, 10);
    let mut store = DiffStore::default();
    let control = ApplyControl::default();
    let progress = |_: &Tally| {};
    let run = Run { control: &control, progress: &progress };
    let id_query = side_query(ConnectionKind::Postgres, crate::sql_table::SqlDialect::POSTGRES, &ns, "t", &info, &["id", "name"], &["id"]).unwrap();
    assert!(id_query.keyset.is_some(), "the primary key is unique: it pages by key");
    let loose = Query { keyset: None, ..id_query.clone() };
    let result = merge(&plan(), SideRead { feed: &mut source, query: loose.clone() }, SideRead { feed: &mut target, query: loose }, &run, &mut store);
    assert_eq!(result.err(), Some(CompareError::DuplicateKey(Side::Source, "2".into())));
}

#[test]
fn rows_of_a_table_that_cannot_roll_back_run_without_a_transaction_and_the_review_says_so() {
    use crate::sql_ddl::apply::{apply, StatementRunner};
    use crate::sql_ddl::{dialect_for, plan as plan_changes, warnings, Change, Severity, TableId};
    struct Counting {
        changed: Vec<Option<u64>>,
        ran: Vec<String>,
    }
    impl StatementRunner for Counting {
        fn run(&mut self, sql: &str) -> Result<(), String> {
            self.ran.push(sql.to_owned());
            Ok(())
        }

        fn run_counted(&mut self, sql: &str) -> Result<Option<u64>, String> {
            self.ran.push(sql.to_owned());
            Ok(self.changed.remove(0))
        }
    }
    let change = |engine: Option<&str>| Change::SyncRows {
        table: TableId { schema: Some("shop".into()), name: "legacy".into() },
        statements: vec!["UPDATE legacy SET a = 1 WHERE id = 1".into(), "UPDATE legacy SET a = 1 WHERE id = 2".into()],
        expected: vec![1, 1],
        deletes: 0,
        updates: 2,
        inserts: 0,
        overrides_identity: false,
        no_rollback: engine.map(str::to_owned),
    };
    for kind in [ConnectionKind::Mysql, ConnectionKind::Mariadb] {
        let dialect = dialect_for(kind).unwrap();
        // InnoDB: a transaction, and no word of caution.
        assert!(plan_changes(dialect, &[change(None)]).transactional);
        assert!(warnings(dialect, &[change(None)]).is_empty());
        // MyISAM: the statements run as they are, and the review says before Execute that a failed or stale sync keeps what ran.
        let planned = plan_changes(dialect, &[change(Some("MyISAM"))]);
        assert!(planned.executable() && !planned.transactional, "{kind:?}");
        let found = warnings(dialect, &[change(Some("MyISAM"))]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].severity, Severity::Caution);
        assert!(found[0].message.contains("shop.legacy") && found[0].message.contains("MyISAM") && found[0].message.contains("cannot roll back") && found[0].message.contains("keeps the statements that ran"), "{}", found[0].message);
        // The first row is stale: nothing can be taken back, so the apply stops there, and the report does not say it was rolled back.
        let mut server = Counting { changed: vec![Some(0), Some(1)], ran: Vec::new() };
        let outcome = apply(&planned, &mut server);
        assert!(!outcome.succeeded() && !outcome.rolled_back && !outcome.transactional);
        assert_eq!(server.changed.len(), 1, "the second statement was not run after the first found its row changed");
        assert!(!server.ran.iter().any(|sql| sql == "BEGIN" || sql == "COMMIT" || sql == "ROLLBACK"), "{:?}", server.ran);
        let report = outcome.report(&planned.steps());
        assert!(report.contains("This table cannot roll back: the 1 statement(s) that ran stay applied.") && !report.contains("was rolled back"), "{report}");
        // The second is stale: the first was written and stays.
        let mut server = Counting { changed: vec![Some(1), Some(0)], ran: Vec::new() };
        let outcome = apply(&planned, &mut server);
        assert!(!outcome.succeeded() && !outcome.rolled_back);
        assert!(outcome.report(&planned.steps()).contains("the 2 statement(s) that ran stay applied."));
    }
}

#[test]
fn sql_server_opens_its_transaction_with_begin_transaction_because_a_bare_begin_starts_a_block() {
    use crate::sql_ddl::apply::{apply, StatementRunner};
    use crate::sql_ddl::{dialect_for, plan as plan_changes, Change, TableId};
    struct Log(Vec<String>);
    impl StatementRunner for Log {
        fn run(&mut self, sql: &str) -> Result<(), String> {
            self.0.push(sql.to_owned());
            Ok(())
        }
    }
    let drop = Change::DropTable { table: TableId { schema: None, name: "t".into() }, cascade: false };
    for (kind, begin) in [
        (ConnectionKind::Mssql, "BEGIN TRANSACTION"),
        (ConnectionKind::Postgres, "BEGIN"),
        (ConnectionKind::Mysql, "BEGIN"),
        (ConnectionKind::Mariadb, "BEGIN"),
        (ConnectionKind::Sqlite, "BEGIN"),
        (ConnectionKind::Duckdb, "BEGIN"),
    ] {
        let dialect = dialect_for(kind).unwrap();
        assert_eq!(dialect.begin_sql(), begin, "{kind:?}");
        // Structure changes and row syncs alike, and the wrapper a SQL mode makes.
        let planned = plan_changes(dialect, std::slice::from_ref(&drop));
        let mut log = Log(Vec::new());
        let outcome = apply(&planned, &mut log);
        assert!(outcome.succeeded());
        if planned.transactional {
            assert_eq!(log.0.iter().find(|sql| sql.starts_with("BEGIN")).map(String::as_str), Some(begin), "{kind:?} {:?}", log.0);
            assert_eq!(log.0.last().map(String::as_str), Some("COMMIT"));
        }
        assert_eq!(crate::sql_ddl::dialect_in_mode(kind, "").unwrap().begin_sql(), begin);
    }
    // The script a Schema Compare makes is wrapped the same way.
    assert_eq!(dialect_for(ConnectionKind::Mssql).unwrap().begin_sql(), "BEGIN TRANSACTION");
}

#[test]
fn an_insert_that_fails_after_identity_insert_on_leaves_it_to_the_session_that_the_apply_discards() {
    use crate::sql_ddl::apply::{apply, StatementRunner};
    use crate::sql_ddl::{dialect_for, plan as plan_changes, Change, TableId};
    struct Failing(Vec<String>);
    impl StatementRunner for Failing {
        fn run(&mut self, sql: &str) -> Result<(), String> {
            self.0.push(sql.to_owned());
            if sql.starts_with("INSERT") {
                return Err("duplicate key".into());
            }
            Ok(())
        }
    }
    let change = Change::SyncRows {
        table: TableId { schema: None, name: "t".into() },
        statements: vec!["SET IDENTITY_INSERT [t] ON".into(), "INSERT INTO [t] (id) VALUES (1)".into(), "SET IDENTITY_INSERT [t] OFF".into()],
        expected: vec![0, 1, 0],
        deletes: 0,
        updates: 0,
        inserts: 1,
        overrides_identity: false,
        no_rollback: None,
    };
    let planned = plan_changes(dialect_for(ConnectionKind::Mssql).unwrap(), &[change]);
    let mut log = Failing(Vec::new());
    let outcome = apply(&planned, &mut log);
    assert!(!outcome.succeeded() && outcome.rolled_back);
    // The OFF is not sent after the failure, and the transaction is rolled back (`SET IDENTITY_INSERT` is not part of it: it belongs to
    // the session). What keeps it from outliving the apply is that the apply's session is its own and is disconnected when the apply
    // ends, which is checked below.
    assert_eq!(log.0.iter().map(String::as_str).collect::<Vec<_>>(), ["SET LOCK_TIMEOUT 10000", "BEGIN TRANSACTION", "SET IDENTITY_INSERT [t] ON", "INSERT INTO [t] (id) VALUES (1)", "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION"]);
    let source = include_str!("../../structure_edit/apply.rs");
    let drop_impl = source.split("impl Drop for DriverApplySession").nth(1).expect("the apply session has a Drop");
    assert!(drop_impl.trim_start().starts_with("{\n    fn drop(&mut self) {\n        let _ = self.session.disconnect();"), "the apply session is disconnected when it goes");
    // …and a session is opened for each apply, never one of the connection's or of a tab.
    let execute = source.split("pub(in crate::app) fn execute(").nth(1).expect("execute").split("impl AppRoot").next().unwrap();
    assert!(execute.contains("DriverApplySession::connect(") && execute.contains("run_apply(job, &mut session.worded(wording))"));
}

#[test]
fn where_a_file_system_cannot_lock_the_age_of_the_folder_decides_and_an_mtime_in_the_future_is_a_run_that_is_starting() {
    use super::spill::{sweep_stale, sweep_without_locks};
    let parent = spill_parent();
    let root = parent.join("tablex-compare");
    let made = |name: &str, age: Option<std::time::Duration>, ahead: Option<std::time::Duration>| {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let lock = std::fs::File::create(dir.join(".lock")).unwrap();
        let time = match (age, ahead) {
            (Some(age), _) => std::time::SystemTime::now() - age,
            (_, Some(ahead)) => std::time::SystemTime::now() + ahead,
            _ => std::time::SystemTime::now(),
        };
        // The folder's own time is what the age rule reads when nothing can be locked; the lock file's when it can.
        lock.set_modified(time).unwrap();
        // Windows opens a folder only with backup semantics, and setting its time needs the attribute right.
        #[cfg(windows)]
        let folder = {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
            std::fs::OpenOptions::new().access_mode(FILE_WRITE_ATTRIBUTES).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(&dir)
        };
        #[cfg(not(windows))]
        let folder = std::fs::File::open(&dir);
        folder.unwrap().set_modified(time).unwrap();
        dir
    };
    std::fs::create_dir_all(&root).unwrap();
    let (day_old, fresh, future) = (made("run-1-1", Some(std::time::Duration::from_secs(3 * 24 * 3600)), None), made("run-2-2", None, None), made("run-3-3", None, Some(std::time::Duration::from_secs(3600))));
    // No file system that cannot lock is at hand: a sweep that is told locks fail takes the same path as one on a share without them.
    sweep_without_locks(&parent);
    assert!(!day_old.exists(), "a folder more than a day old is a run that is over");
    assert!(fresh.exists(), "a folder made a moment ago is not");
    assert!(future.exists(), "a time in the future says nothing of age: the run is starting, not dead");
    // Where locks work, a lock file with a time in the future is not an old one either.
    let future_lock = made("run-4-4", None, Some(std::time::Duration::from_secs(3600)));
    sweep_stale(&parent);
    assert!(future_lock.exists() && fresh.exists());
    let _ = std::fs::remove_dir_all(&parent);
}

#[test]
fn a_real_error_after_a_stale_statement_is_told_and_a_run_that_stopped_looking_says_at_least() {
    use crate::sql_ddl::apply::{apply, StatementRunner};
    use crate::sql_ddl::{dialect_for, plan as plan_changes, Change, TableId};
    struct Server {
        changed: Vec<Option<u64>>,
        fail_at: Option<usize>,
        ran: usize,
    }
    impl StatementRunner for Server {
        fn run(&mut self, _: &str) -> Result<(), String> {
            Ok(())
        }

        fn run_counted(&mut self, _: &str) -> Result<Option<u64>, String> {
            self.ran += 1;
            if self.fail_at == Some(self.ran - 1) {
                return Err("deadlock detected".into());
            }
            Ok(self.changed.remove(0))
        }
    }
    let change = |count: usize| Change::SyncRows {
        table: TableId { schema: None, name: "t".into() },
        statements: (0..count).map(|at| format!("DELETE FROM t WHERE id = {at}")).collect(),
        expected: vec![1; count],
        deletes: count as u64,
        updates: 0,
        inserts: 0,
        overrides_identity: false,
        no_rollback: None,
    };
    let dialect = dialect_for(ConnectionKind::Postgres).unwrap();
    // The first statement is stale, the second is refused by the server: the error is what stopped the run, and it is not lost.
    let planned = plan_changes(dialect, &[change(3)]);
    let mut server = Server { changed: vec![Some(0), Some(1), Some(1)], fail_at: Some(1), ran: 0 };
    let outcome = apply(&planned, &mut server);
    assert!(!outcome.succeeded() && outcome.rolled_back);
    let report = outcome.report(&planned.steps());
    assert!(
        report.starts_with("Statement 2 of 3 failed: deadlock detected\nDELETE FROM t WHERE id = 1\n1 statement changed a different number of rows than it should have")
            && report.contains("1. changed 0 of 1 row: DELETE FROM t WHERE id = 0")
            && report.contains("The transaction was rolled back"),
        "{report}"
    );
    // A stale statement alone is told as before, with no error line.
    let mut server = Server { changed: vec![Some(0), Some(1), Some(1)], fail_at: None, ran: 0 };
    let outcome = apply(&planned, &mut server);
    assert!(outcome.report(&planned.steps()).starts_with("1 statement changed a different number of rows than it should have"));
    // After the fifth the run stops looking: it says there may be more.
    let planned = plan_changes(dialect, &[change(9)]);
    let outcome = apply(&planned, &mut Server { changed: vec![Some(0); 9], fail_at: None, ran: 0 });
    let report = outcome.report(&planned.steps());
    assert!(report.starts_with("At least 5 statements changed a different number of rows than they should have"), "{report}");
    // Four stale statements of nine are told as four.
    let outcome = apply(&planned, &mut Server { changed: vec![Some(0), Some(0), Some(0), Some(0), Some(1), Some(1), Some(1), Some(1), Some(1)], fail_at: None, ran: 0 });
    assert!(outcome.report(&planned.steps()).starts_with("4 statements changed"));
}
