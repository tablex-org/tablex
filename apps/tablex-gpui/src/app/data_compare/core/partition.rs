//! Partition mode: the same compare when the two sides do not arrive in one order (a text key the server sorts by a collation, a
//! key it has no index for). Each side is read once, in any order, and every row is written to one of [`PARTITIONS`] files by the
//! hash of its key; then the files of one partition are compared in memory, a hash map of the source rows against the stream of
//! the target rows. Memory is one partition (a sixty-fourth of a side) and temporary disk is the two sides' keys and cells; the files
//! are removed when the compare ends, however it ends.
//!
//! The differences come out in the order of the partitions, not of the key.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;


use super::super::super::data_transfer::reader::{Cursor, PageFeed, ReadError, SnapshotState};
use super::merge::{Run, SideRead};
use super::spill::Spill;
use super::value::{self, cells_equal, column_index};
use super::{CompareError, DiffRow, DiffSink, Plan, Side, Status, Tally, Walked};
use crate::grid_arrow::{ArrowCellReader, BinaryDisplay};

pub(in crate::app) const PARTITIONS: usize = 64;
/// A partition whose source rows are more than this does not fit the memory it is allowed.
const PARTITION_BYTES: u64 = 384 * 1024 * 1024;

fn file_name(side: Side, partition: usize) -> String {
    format!("{}-{partition}", if side == Side::Source { "s" } else { "t" })
}

fn io_error(error: std::io::Error) -> CompareError {
    CompareError::Failed(t!("data_compare.err_spill", error = error.to_string()).into_owned())
}

fn push_u32(out: &mut Vec<u8>, value: usize) {
    out.extend_from_slice(&(value as u32).to_le_bytes());
}

/// One row of a page as a record: `key len · key · (cell len · cell)* · (0 | 1 · text len · text)*`.
fn record(plan: &Plan, readers: &[Option<ArrowCellReader<'_>>], encoded: &value::EncodedPage, row: usize, out: &mut Vec<u8>) {
    out.clear();
    let key = encoded.key(row);
    push_u32(out, key.len());
    out.extend_from_slice(key);
    for column in 0..plan.columns.len() {
        let cell = encoded.cell(row, column);
        push_u32(out, cell.len());
        out.extend_from_slice(cell);
    }
    let mut buffer = String::new();
    for reader in readers {
        match reader.as_ref().filter(|reader| !reader.is_null(row)) {
            Some(reader) => {
                let text = reader.text(row, &mut buffer);
                out.push(1);
                push_u32(out, text.len());
                out.extend_from_slice(text.as_bytes());
            }
            None => out.push(0),
        }
    }
}

/// A record read back.
struct Parsed<'a> {
    cells: Vec<&'a [u8]>,
    text_at: usize,
    bytes: &'a [u8],
}

fn take_u32(bytes: &[u8], at: &mut usize) -> usize {
    let value = u32::from_le_bytes(bytes[*at..*at + 4].try_into().unwrap_or([0; 4])) as usize;
    *at += 4;
    value
}

/// The part of a record after its key.
fn parse(bytes: &[u8], columns: usize) -> Parsed<'_> {
    let mut at = 0;
    let mut cells = Vec::with_capacity(columns);
    for _ in 0..columns {
        let length = take_u32(bytes, &mut at);
        cells.push(&bytes[at..at + length]);
        at += length;
    }
    Parsed { cells, text_at: at, bytes }
}

impl Parsed<'_> {
    fn texts(&self, columns: usize) -> Vec<Option<String>> {
        let mut at = self.text_at;
        (0..columns)
            .map(|_| {
                let present = self.bytes[at];
                at += 1;
                (present == 1).then(|| {
                    let length = take_u32(self.bytes, &mut at);
                    let text = String::from_utf8_lossy(&self.bytes[at..at + length]).into_owned();
                    at += length;
                    text
                })
            })
            .collect()
    }
}

fn partition_of(key: &[u8]) -> usize {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut hasher);
    (hasher.finish() % PARTITIONS as u64) as usize
}

/// Reads one side whole into the partition files; returns the rows read.
fn spill_side<F: PageFeed>(plan: &Plan, side: Side, read: SideRead<'_, F>, run: &Run<'_>, spill: &Spill, tally: &mut Tally) -> Result<(), CompareError> {
    let mut writers = Vec::with_capacity(PARTITIONS);
    for partition in 0..PARTITIONS {
        writers.push(BufWriter::new(spill.create_file(&file_name(side, partition)).map_err(io_error)?));
    }
    let mut cursor = Cursor::new(read.query);
    let mut buffer = Vec::new();
    loop {
        if run.control.is_cancelled() {
            return Err(CompareError::Cancelled);
        }
        let page = match cursor.next(read.feed) {
            Ok(Some(page)) => page,
            Ok(None) => break,
            Err(ReadError::Cancelled) => return Err(CompareError::Cancelled),
            Err(other) => return Err(CompareError::Read(other.to_string())),
        };
        let encoded = value::encode_page(plan, side, &page.batch, &page.columns)?;
        // The readers of the page's columns, once for the page (the text of a cell is what a diff row shows).
        let readers: Vec<Option<ArrowCellReader<'_>>> = plan.columns.iter().map(|column| column_index(&page.columns, column.name_on(side)).map(|index| ArrowCellReader::new(page.batch.column(index).as_ref(), BinaryDisplay::Hex))).collect();
        for row in 0..encoded.rows {
            record(plan, &readers, &encoded, row, &mut buffer);
            let writer = &mut writers[partition_of(encoded.key(row))];
            writer.write_all(&(buffer.len() as u32).to_le_bytes()).map_err(io_error)?;
            writer.write_all(&buffer).map_err(io_error)?;
        }
        match side {
            Side::Source => tally.source_rows += encoded.rows as u64,
            Side::Target => tally.target_rows += encoded.rows as u64,
        }
        (run.progress)(tally);
    }
    for mut writer in writers {
        writer.flush().map_err(io_error)?;
    }
    Ok(())
}

/// The records of a partition file, one at a time: `(key, rest)`.
fn read_records(path: &Path, mut each: impl FnMut(Vec<u8>, Vec<u8>) -> Result<(), CompareError>) -> Result<(), CompareError> {
    let mut reader = BufReader::new(std::fs::File::open(path).map_err(io_error)?);
    loop {
        let mut length = [0u8; 4];
        match reader.read_exact(&mut length) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => return Err(io_error(error)),
        }
        let mut bytes = vec![0u8; u32::from_le_bytes(length) as usize];
        reader.read_exact(&mut bytes).map_err(io_error)?;
        let key_length = u32::from_le_bytes(bytes[..4].try_into().unwrap_or([0; 4])) as usize;
        let rest = bytes.split_off(4 + key_length);
        let key = bytes.split_off(4);
        each(key, rest)?;
    }
}

fn key_text(plan: &Plan, texts: &[Option<String>]) -> String {
    value::describe_key(&plan.key.iter().map(|at| texts[*at].clone()).collect::<Vec<_>>())
}

/// Compares two sides that arrive in no known order. Both sides are only read; `spill_dir` is where the temporary files go.
pub(in crate::app) fn partition_compare<S: PageFeed, T: PageFeed>(
    plan: &Plan,
    source: SideRead<'_, S>,
    target: SideRead<'_, T>,
    run: &Run<'_>,
    sink: &mut dyn DiffSink,
    spill_dir: &Path,
) -> Walked {
    let spill = Spill::create(spill_dir).map_err(io_error)?;
    let mut tally = Tally::default();
    let mut snapshots = Vec::new();
    for (side, state) in [(Side::Source, source.feed.begin_table()), (Side::Target, target.feed.begin_table())] {
        if let SnapshotState::Unavailable(reason) = state {
            snapshots.push((side, reason));
        }
    }
    let spilled = spill_side(plan, Side::Source, SideRead { feed: &mut *source.feed, query: source.query }, run, &spill, &mut tally);
    source.feed.end_table();
    let spilled = spilled.and_then(|()| spill_side(plan, Side::Target, SideRead { feed: &mut *target.feed, query: target.query }, run, &spill, &mut tally));
    target.feed.end_table();
    spilled?;
    let columns = plan.columns.len();
    tally.same = 0;
    for partition in 0..PARTITIONS {
        if run.control.is_cancelled() {
            return Err(CompareError::Cancelled);
        }
        // Each side of a partition is held in memory in turn (the target's keys are remembered to find a repeated one): both are bounded.
        let source_path = spill.path(&file_name(Side::Source, partition));
        let target_path = spill.path(&file_name(Side::Target, partition));
        for path in [&source_path, &target_path] {
            if std::fs::metadata(path).map_err(io_error)?.len() > PARTITION_BYTES {
                return Err(CompareError::Failed(t!("data_compare.err_partition_big").into_owned()));
            }
        }
        let mut held: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
        read_records(&source_path, |key, rest| {
            if held.contains_key(&key) {
                let texts = parse(&rest, columns).texts(columns);
                return Err(CompareError::DuplicateKey(Side::Source, key_text(plan, &texts)));
            }
            held.insert(key, rest);
            Ok(())
        })?;
        let mut seen: std::collections::HashSet<Vec<u8>> = std::collections::HashSet::new();
        read_records(&target_path, |key, rest| {
            if !seen.insert(key.clone()) {
                let texts = parse(&rest, columns).texts(columns);
                return Err(CompareError::DuplicateKey(Side::Target, key_text(plan, &texts)));
            }
            let theirs = parse(&rest, columns);
            match held.remove(&key) {
                None => {
                    tally.only_target += 1;
                    if sink.wants() {
                        sink.push(DiffRow { status: Status::OnlyTarget, source: None, target: Some(theirs.texts(columns)), changed: Vec::new() });
                    } else {
                        sink.skip();
                    }
                }
                Some(own) => {
                    let ours = parse(&own, columns);
                    let changed: Vec<u32> = (0..columns).filter(|at| !cells_equal(plan.columns[*at].kind, plan.tolerance, ours.cells[*at], theirs.cells[*at])).map(|at| at as u32).collect();
                    if changed.is_empty() {
                        tally.same += 1;
                    } else {
                        tally.different += 1;
                        if sink.wants() {
                            sink.push(DiffRow { status: Status::Different, source: Some(ours.texts(columns)), target: Some(theirs.texts(columns)), changed });
                        } else {
                            sink.skip();
                        }
                    }
                }
            }
            Ok(())
        })?;
        for (_, rest) in held {
            tally.only_source += 1;
            if sink.wants() {
                sink.push(DiffRow { status: Status::OnlySource, source: Some(parse(&rest, columns).texts(columns)), target: None, changed: Vec::new() });
            } else {
                sink.skip();
            }
        }
        (run.progress)(&tally);
    }
    Ok((tally, snapshots))
}
