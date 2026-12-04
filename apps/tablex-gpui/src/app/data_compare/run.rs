//! Running a compare off the UI thread: a session of its own for each side, both read-only, and the walk of `core`.
//!
//! **Dedicated sessions.** Each side is a [`PageReader`] opened from the connection's profile exactly as the data transfer and Schema
//! Compare open theirs (`secondary_session_spec`), never a SQL tab's: a compare must not join a transaction of the user's, queue
//! behind what they run, or leave a statement on their session. The reader runs every statement read-only where the driver can,
//! pins the session to UTC where a server converts timestamps by its zone, and holds one snapshot per table where the dialect has
//! one; it refuses anything but one plain read. Nothing is ever written to either side.
//!
//! **Cancelling.** One [`ApplyControl`] is shared by both readers (only one statement runs at a time): Cancel sets its flag and calls
//! the driver's cancel of the statement in flight, and the walk looks at the flag between pages. Both sessions go when the run ends.
//!
//! **Modes.** Merge is the fast one and needs both sides in the order of the key as bytes; when a side is not (see
//! [`CompareError::OrderMismatch`]) the run goes on in Partition mode on the same sessions, said in the result.

use std::path::PathBuf;
use std::sync::Arc;

use super::super::data_transfer::reader::{PageFeed, PageReader, Query};
use super::super::structure_edit::apply::{ApplyControl, SessionSpec};
use super::core::merge::{merge, Run, SideRead};
use super::core::partition::partition_compare;
use super::core::{CompareError, DiffStore, Plan, Side, Tally};
use crate::connections::ConnectionKind;

/// How the sides are compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(in crate::app) enum Mode {
    /// Merge, and Partition when a side is not in the order Merge needs.
    #[default]
    Auto,
    Merge,
    Partition,
}

/// Where the pages of one side come from.
pub(in crate::app) enum FeedSource {
    Driver { spec: Box<SessionSpec>, read_only: bool, kind: ConnectionKind, database: Option<String> },
    #[cfg(test)]
    Injected(Box<dyn FnOnce() -> Box<dyn PageFeed + Send> + Send>),
}

impl FeedSource {
    pub(super) fn open(self, control: &Arc<ApplyControl>) -> Result<Box<dyn PageFeed + Send>, String> {
        match self {
            Self::Driver { spec, read_only, kind, database } => PageReader::open(*spec, Arc::clone(control), read_only, kind, database).map(|reader| Box::new(reader) as Box<dyn PageFeed + Send>).map_err(|error| error.to_string()),
            #[cfg(test)]
            Self::Injected(make) => Ok(make()),
        }
    }
}

impl PageFeed for Box<dyn PageFeed + Send> {
    fn fetch(&mut self, query: &Query, offset: u64, limit: u64) -> Result<super::super::data_transfer::reader::Page, super::super::data_transfer::reader::ReadError> {
        (**self).fetch(query, offset, limit)
    }

    fn dialect(&self) -> Option<super::super::results::copy::SqlTarget> {
        (**self).dialect()
    }

    fn begin_table(&mut self) -> super::super::data_transfer::reader::SnapshotState {
        (**self).begin_table()
    }

    fn end_table(&mut self) {
        (**self).end_table()
    }

    fn notes(&self) -> Vec<String> {
        (**self).notes()
    }
}

/// One side of a run.
pub(in crate::app) struct SideJob {
    pub(in crate::app) source: FeedSource,
    pub(in crate::app) query: Query,
}

pub(in crate::app) struct Job {
    pub(in crate::app) plan: Plan,
    pub(in crate::app) source: SideJob,
    pub(in crate::app) target: SideJob,
    pub(in crate::app) mode: Mode,
    pub(in crate::app) control: Arc<ApplyControl>,
    /// Where Partition mode puts its temporary files.
    pub(in crate::app) spill_dir: PathBuf,
    /// The most differing rows kept (see [`super::core::KEEP_LIMIT`]).
    pub(in crate::app) keep: usize,
}

/// What a finished run found.
#[derive(Debug)]
pub(in crate::app) struct Done {
    pub(in crate::app) store: DiffStore,
    pub(in crate::app) tally: Tally,
    /// The mode that produced the result.
    pub(in crate::app) mode: Mode,
    /// Merge was tried and a side was not in key order.
    pub(in crate::app) fell_back: bool,
    /// A side without a snapshot: why.
    pub(in crate::app) snapshots: Vec<(Side, &'static str)>,
}

/// Cancels `control` on a thread of its own: cancelling the statement in flight is a round trip to the server, not for the UI thread.
pub(in crate::app) fn cancel_off_thread(control: Arc<ApplyControl>) {
    std::thread::spawn(move || control.cancel());
}

/// Runs `job`, blocking: call it off the UI thread. `progress` hears the tally after each page.
pub(in crate::app) fn run(job: Job, progress: &(dyn Fn(&Tally) + Sync)) -> Result<Done, CompareError> {
    let Job { plan, source, target, mode, control, spill_dir, keep } = job;
    let mut source_feed = source.source.open(&control).map_err(|message| CompareError::Read(t!("data_compare.err_open", side = t!("data_compare.source"), error = message).into_owned()))?;
    let mut target_feed = target.source.open(&control).map_err(|message| CompareError::Read(t!("data_compare.err_open", side = t!("data_compare.target"), error = message).into_owned()))?;
    let run = Run { control: &control, progress };
    let mut fell_back = false;
    if mode != Mode::Partition {
        let mut store = DiffStore::with_limit(keep);
        match merge(&plan, SideRead { feed: &mut source_feed, query: source.query.clone() }, SideRead { feed: &mut target_feed, query: target.query.clone() }, &run, &mut store) {
            Ok((tally, snapshots)) => return Ok(Done { store, tally, mode: Mode::Merge, fell_back: false, snapshots }),
            Err(CompareError::OrderMismatch(_)) if mode == Mode::Auto => fell_back = true,
            Err(error) => return Err(error),
        }
    }
    let mut store = DiffStore::with_limit(keep);
    let (tally, snapshots) = partition_compare(&plan, SideRead { feed: &mut source_feed, query: source.query }, SideRead { feed: &mut target_feed, query: target.query }, &run, &mut store, &spill_dir)?;
    Ok(Done { store, tally, mode: Mode::Partition, fell_back, snapshots })
}

/// The statements of the second pass: the same walk, handing every difference to `each` instead of keeping it. `kinds` says which
/// statuses are wanted; `each` returns `false` to stop.
pub(in crate::app) struct Stream<'a> {
    pub(in crate::app) each: &'a mut dyn FnMut(super::core::DiffRow) -> bool,
    pub(in crate::app) wanted: [bool; 3],
    pub(in crate::app) stopped: bool,
}

impl super::core::DiffSink for Stream<'_> {
    fn wants(&self) -> bool {
        !self.stopped
    }

    fn push(&mut self, row: super::core::DiffRow) {
        let wanted = match row.status {
            super::core::Status::Different => self.wanted[0],
            super::core::Status::OnlySource => self.wanted[1],
            super::core::Status::OnlyTarget => self.wanted[2],
        };
        if wanted && !(self.each)(row) {
            self.stopped = true;
        }
    }
}

/// Runs the compare of `job` a second time in the mode that produced the first result, passing every difference of the wanted
/// statuses to `each` as it is found (nothing is kept): for a script of a diff too big to keep. Blocking.
pub(in crate::app) fn stream(job: Job, mode: Mode, wanted: [bool; 3], each: &mut dyn FnMut(super::core::DiffRow) -> bool, progress: &(dyn Fn(&Tally) + Sync)) -> Result<Tally, CompareError> {
    let Job { plan, source, target, control, spill_dir, .. } = job;
    let mut source_feed = source.source.open(&control).map_err(CompareError::Read)?;
    let mut target_feed = target.source.open(&control).map_err(CompareError::Read)?;
    let run = Run { control: &control, progress };
    let mut sink = Stream { each, wanted, stopped: false };
    let (tally, _) = match mode {
        Mode::Partition => partition_compare(&plan, SideRead { feed: &mut source_feed, query: source.query }, SideRead { feed: &mut target_feed, query: target.query }, &run, &mut sink, &spill_dir)?,
        _ => merge(&plan, SideRead { feed: &mut source_feed, query: source.query }, SideRead { feed: &mut target_feed, query: target.query }, &run, &mut sink)?,
    };
    Ok(tally)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::data_compare::core::tests::{feed_of, plan_of};

    fn job(source: Vec<(i64, Option<&str>)>, target: Vec<(i64, Option<&str>)>, mode: Mode) -> Job {
        let (source, target) = (feed_of(&source, 3), feed_of(&target, 4));
        Job {
            plan: plan_of(),
            source: SideJob { source: FeedSource::Injected(Box::new(move || source)), query: Query::new(None, "SELECT * FROM s".into()) },
            target: SideJob { source: FeedSource::Injected(Box::new(move || target)), query: Query::new(None, "SELECT * FROM t".into()) },
            mode,
            control: Arc::new(ApplyControl::default()),
            spill_dir: super::super::core::spill::default_parent(),
            keep: super::super::core::KEEP_LIMIT,
        }
    }

    #[test]
    fn auto_merges_and_falls_back_to_partition_when_a_side_is_out_of_order() {
        let ordered = vec![(1, Some("a")), (2, Some("b")), (3, Some("c"))];
        let done = run(job(ordered.clone(), vec![(1, Some("a")), (2, Some("x")), (4, Some("d"))], Mode::Auto), &|_| {}).unwrap();
        assert_eq!((done.mode, done.fell_back, done.tally.same, done.tally.different, done.tally.only_source, done.tally.only_target), (Mode::Merge, false, 1, 1, 1, 1));
        // The source is not in the key's byte order: Auto goes on in Partition mode and says so; Merge alone refuses.
        let shuffled = vec![(3, Some("c")), (1, Some("a")), (2, Some("b"))];
        let done = run(job(shuffled.clone(), ordered.clone(), Mode::Auto), &|_| {}).unwrap();
        assert_eq!((done.mode, done.fell_back, done.tally.same, done.tally.differences()), (Mode::Partition, true, 3, 0));
        assert_eq!(run(job(shuffled.clone(), ordered.clone(), Mode::Merge), &|_| {}).err(), Some(CompareError::OrderMismatch(Side::Source)));
        let done = run(job(shuffled, ordered, Mode::Partition), &|_| {}).unwrap();
        assert_eq!((done.mode, done.fell_back), (Mode::Partition, false));
    }

    #[test]
    fn the_second_pass_streams_the_wanted_statuses_and_keeps_nothing() {
        let mut seen = Vec::new();
        let tally = stream(
            job(vec![(1, Some("a")), (2, Some("b")), (5, Some("e"))], vec![(1, Some("A")), (3, Some("c")), (5, Some("e"))], Mode::Merge),
            Mode::Merge,
            [true, true, false],
            &mut |row| {
                seen.push((row.status, row.source.as_ref().or(row.target.as_ref()).unwrap()[0].clone().unwrap()));
                true
            },
            &|_| {},
        )
        .unwrap();
        assert_eq!(seen, [(super::super::core::Status::Different, "1".to_owned()), (super::super::core::Status::OnlySource, "2".to_owned())]);
        assert_eq!((tally.different, tally.only_source, tally.only_target), (1, 1, 1), "the tally still counts what was not wanted");
    }

    #[test]
    fn a_diff_over_the_limit_is_counted_and_its_whole_script_comes_from_a_second_pass() {
        use super::super::core::script::{ScriptOptions, ScriptTarget, ScriptWriter};
        let source: Vec<(i64, Option<&str>)> = (1..=9).map(|id| (id, Some("s"))).collect();
        let target: Vec<(i64, Option<&str>)> = vec![(4, Some("t")), (20, Some("x"))];
        let mut first = job(source.clone(), target.clone(), Mode::Merge);
        first.keep = 3;
        let done = run(first, &|_| {}).unwrap();
        assert!(done.store.truncated, "more differences than are kept");
        assert_eq!((done.store.rows.len(), done.tally.different, done.tally.only_source, done.tally.only_target), (3, 1, 8, 1), "the rest is counted");
        // The second pass writes every difference of the wanted kinds, not only the three that were kept.
        let sql = super::super::read::sql_target(ConnectionKind::Postgres, crate::sql_table::SqlDialect::POSTGRES);
        let script_target = ScriptTarget { sql, table: "\"t\"".into(), kind: ConnectionKind::Postgres };
        let plan = plan_of();
        let parent = super::super::core::tests::spill_parent();
        let spill = super::super::core::spill::Spill::create(&parent).unwrap();
        let mut writer = ScriptWriter::new(&plan, &script_target, ScriptOptions { guard_updates: false }, Some(&spill)).unwrap();
        stream(job(source, target, Mode::Merge), Mode::Merge, [true, true, false], &mut |row| writer.add(&row).is_ok(), &|_| {}).unwrap();
        let mut statements: Vec<String> = Vec::new();
        let counts = writer
            .finish(&mut |statement| {
                statements.push(statement.sql.clone());
                Ok(())
            })
            .unwrap();
        assert_eq!((counts.updates, counts.inserts, counts.deletes), (1, 8, 0));
        // The update comes before the inserts although key 4 arrives after the rows 1 to 3 that are inserted.
        assert_eq!(statements.len(), 2, "{statements:?}");
        drop(spill);
        let _ = std::fs::remove_dir_all(&parent);
        assert!(statements.iter().any(|sql| sql.starts_with("UPDATE \"t\" SET \"name\" = 's' WHERE \"id\" = 4")));
    }
}
