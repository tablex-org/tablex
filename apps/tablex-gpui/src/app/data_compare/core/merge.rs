//! Merge mode: both sides are read in the order of the key, one page of each in memory, and walked together like the two halves of
//! a merge sort. A key only the source has is a row to insert, a key only the target has is a row to delete, a key both have is
//! equal or different by its cells. Memory is two pages whatever the tables.
//!
//! The walk is right only when both sides really arrive in the order the walk assumes: the order of the key *as bytes*. A server
//! that orders text by a collation (or numbers as text) disagrees, and the walk would call matching rows one-sided. So every key is
//! checked against the one before it: a key that is lower is [`CompareError::OrderMismatch`] (the caller falls back to Partition
//! mode, which does not depend on order) and one that is equal is [`CompareError::DuplicateKey`].

use super::super::super::data_transfer::reader::{Cursor, Page, PageFeed, Query, ReadError, SnapshotState};
use super::super::super::structure_edit::apply::ApplyControl;
use super::value::{self, cells_equal, describe_key, EncodedPage};
use super::{CompareError, DiffRow, DiffSink, Plan, Side, Status, Tally, Walked};

/// What a compare tells while it runs.
pub(in crate::app) struct Run<'a> {
    pub(in crate::app) control: &'a ApplyControl,
    /// Called after each page with the tally so far.
    pub(in crate::app) progress: &'a dyn Fn(&Tally),
}

/// One side: where its pages come from and what is asked of it.
pub(in crate::app) struct SideRead<'a, F: PageFeed> {
    pub(in crate::app) feed: &'a mut F,
    pub(in crate::app) query: Query,
}

struct Loaded {
    page: Page,
    encoded: EncodedPage,
}

/// The rows of one side, one at a time, in the order they arrive, checked to be in key order.
struct Cursor2<'a, F: PageFeed> {
    feed: &'a mut F,
    cursor: Cursor,
    side: Side,
    loaded: Option<Loaded>,
    row: usize,
    exhausted: bool,
    /// The key of the row consumed last.
    previous: Vec<u8>,
    has_previous: bool,
    /// The current row's key was checked against `previous`.
    checked: bool,
    rows: u64,
}

fn read_error(error: ReadError) -> CompareError {
    match error {
        ReadError::Cancelled => CompareError::Cancelled,
        other => CompareError::Read(other.to_string()),
    }
}

impl<'a, F: PageFeed> Cursor2<'a, F> {
    fn new(side: Side, read: SideRead<'a, F>) -> Self {
        Self { feed: read.feed, cursor: Cursor::new(read.query), side, loaded: None, row: 0, exhausted: false, previous: Vec::new(), has_previous: false, checked: false, rows: 0 }
    }

    /// Makes the next row the current one; `false` when the side has no more. Reads a page when the one in hand is used up.
    fn ensure(&mut self, plan: &Plan, run: &Run<'_>) -> Result<bool, CompareError> {
        loop {
            if self.loaded.as_ref().is_some_and(|loaded| self.row < loaded.encoded.rows) {
                if !self.checked {
                    self.check_order(plan)?;
                }
                return Ok(true);
            }
            if self.exhausted {
                return Ok(false);
            }
            if run.control.is_cancelled() {
                return Err(CompareError::Cancelled);
            }
            match self.cursor.next(self.feed).map_err(read_error)? {
                Some(page) => {
                    let encoded = value::encode_page(plan, self.side, &page.batch, &page.columns)?;
                    self.rows += encoded.rows as u64;
                    self.loaded = Some(Loaded { page, encoded });
                    self.row = 0;
                }
                None => {
                    self.exhausted = true;
                    self.loaded = None;
                }
            }
        }
    }

    fn check_order(&mut self, plan: &Plan) -> Result<(), CompareError> {
        self.checked = true;
        if !self.has_previous {
            return Ok(());
        }
        match self.key().cmp(self.previous.as_slice()) {
            std::cmp::Ordering::Greater => Ok(()),
            std::cmp::Ordering::Less => Err(CompareError::OrderMismatch(self.side)),
            std::cmp::Ordering::Equal => {
                let key = self.key_text(plan);
                Err(CompareError::DuplicateKey(self.side, key))
            }
        }
    }

    fn key(&self) -> &[u8] {
        match &self.loaded {
            Some(loaded) => loaded.encoded.key(self.row),
            None => &[],
        }
    }

    fn key_text(&self, plan: &Plan) -> String {
        let row = self.display(plan);
        describe_key(&plan.key.iter().map(|at| row[*at].clone()).collect::<Vec<_>>())
    }

    fn cell(&self, column: usize) -> &[u8] {
        self.loaded.as_ref().map_or(&[], |loaded| loaded.encoded.cell(self.row, column))
    }

    fn display(&self, plan: &Plan) -> Vec<Option<String>> {
        match &self.loaded {
            Some(Loaded { page, .. }) => value::display_row(plan, self.side, &page.batch, &page.columns, self.row),
            None => Vec::new(),
        }
    }

    /// The current row is dealt with.
    fn consume(&mut self) {
        if let Some(loaded) = &self.loaded {
            self.previous.clear();
            self.previous.extend_from_slice(loaded.encoded.key(self.row));
        }
        self.has_previous = true;
        self.checked = false;
        self.row += 1;
    }
}

/// Walks both sides in key order and hands every difference to `sink`. Both sides are only read, each inside the snapshot its
/// session can hold. Returns the tally and, for each side that has no snapshot, why.
pub(in crate::app) fn merge<S: PageFeed, T: PageFeed>(
    plan: &Plan,
    source: SideRead<'_, S>,
    target: SideRead<'_, T>,
    run: &Run<'_>,
    sink: &mut dyn DiffSink,
) -> Walked {
    let mut snapshots = Vec::new();
    for (side, state) in [(Side::Source, source.feed.begin_table()), (Side::Target, target.feed.begin_table())] {
        if let SnapshotState::Unavailable(reason) = state {
            snapshots.push((side, reason));
        }
    }
    let mut a = Cursor2::new(Side::Source, source);
    let mut b = Cursor2::new(Side::Target, target);
    let result = walk(plan, &mut a, &mut b, run, sink);
    a.feed.end_table();
    b.feed.end_table();
    result.map(|tally| (tally, snapshots))
}

fn walk<S: PageFeed, T: PageFeed>(plan: &Plan, a: &mut Cursor2<'_, S>, b: &mut Cursor2<'_, T>, run: &Run<'_>, sink: &mut dyn DiffSink) -> Result<Tally, CompareError> {
    let mut tally = Tally::default();
    let mut changed: Vec<u32> = Vec::new();
    let mut reported = (0u64, 0u64);
    loop {
        let (has_a, has_b) = (a.ensure(plan, run)?, b.ensure(plan, run)?);
        // One tick per page of either side, not per row.
        if (a.rows, b.rows) != reported {
            reported = (a.rows, b.rows);
            tally.source_rows = a.rows;
            tally.target_rows = b.rows;
            (run.progress)(&tally);
        }
        let order = match (has_a, has_b) {
            (false, false) => break,
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            (true, true) => a.key().cmp(b.key()),
        };
        match order {
            std::cmp::Ordering::Less => {
                tally.only_source += 1;
                if sink.wants() {
                    sink.push(DiffRow { status: Status::OnlySource, source: Some(a.display(plan)), target: None, changed: Vec::new() });
                } else {
                    sink.skip();
                }
                a.consume();
            }
            std::cmp::Ordering::Greater => {
                tally.only_target += 1;
                if sink.wants() {
                    sink.push(DiffRow { status: Status::OnlyTarget, source: None, target: Some(b.display(plan)), changed: Vec::new() });
                } else {
                    sink.skip();
                }
                b.consume();
            }
            std::cmp::Ordering::Equal => {
                changed.clear();
                for (at, column) in plan.columns.iter().enumerate() {
                    if !cells_equal(column.kind, plan.tolerance, a.cell(at), b.cell(at)) {
                        changed.push(at as u32);
                    }
                }
                if changed.is_empty() {
                    tally.same += 1;
                } else {
                    tally.different += 1;
                    if sink.wants() {
                        sink.push(DiffRow { status: Status::Different, source: Some(a.display(plan)), target: Some(b.display(plan)), changed: changed.clone() });
                    } else {
                        sink.skip();
                    }
                }
                a.consume();
                b.consume();
            }
        }
        // Between pages `ensure` looks at the cancel; a long page of equal rows is cut up here.
        if (tally.same + tally.different + tally.only_source + tally.only_target) % 4096 == 0 && run.control.is_cancelled() {
            return Err(CompareError::Cancelled);
        }
    }
    tally.source_rows = a.rows;
    tally.target_rows = b.rows;
    (run.progress)(&tally);
    Ok(tally)
}
