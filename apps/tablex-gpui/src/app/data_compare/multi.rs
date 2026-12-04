//! Many tables in one run, off the UI thread.
//!
//! **Bounded memory.** The tables are compared one after another and a run keeps only each pair's counts (the walk is given a store that
//! keeps no row); the differences of the pair the user looks at are read again when it is picked. The script of the ticked pairs is made
//! by a second walk of each pair that streams its statements into sections (in memory up to a share of a budget, then in files in a
//! private folder), and the sections are written in the order of the foreign keys: every table's deletes children first, then the updates,
//! then the inserts parents first.

use std::sync::Arc;

use super::super::structure_edit::apply::ApplyControl;
use crate::sql_ddl::compare::one_line;
use super::core::pairing::{parents_first, PairStatus};
use super::core::script::{ScriptCounts, ScriptOptions, ScriptWriter};
use super::core::spill::Spill;
use super::core::{CompareError, Tally};
use super::pair::{End, Options};
use super::run::{self, Mode};

/// A pair to run: its position in the list, and the table on each side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct Item {
    pub(in crate::app) index: usize,
    pub(in crate::app) source: String,
    pub(in crate::app) target: String,
}

/// What the run tells the tab as it goes.
pub(in crate::app) enum Event {
    Started(usize),
    /// The tally so far of the pair being walked.
    Progress(Tally),
    Finished(usize, Result<Tally, String>),
}

/// Compares the pairs one after another, keeping nothing but the counts. A pair that fails is an error in its own row and the run goes
/// on; Cancel ends the whole run.
pub(in crate::app) fn run_pairs(source: &End, target: &End, items: &[Item], options: &Options, mode: Mode, control: &Arc<ApplyControl>, each: &(dyn Fn(Event) + Sync)) -> Result<(), CompareError> {
    let mut source_catalog = source.access.clone().catalog(&source.namespace).map_err(CompareError::Failed)?;
    let mut target_catalog = target.access.clone().catalog(&target.namespace).map_err(CompareError::Failed)?;
    for item in items {
        if control.is_cancelled() {
            return Err(CompareError::Cancelled);
        }
        each(Event::Started(item.index));
        let result = (|| {
            let prepared = super::pair::prepare(source, &mut *source_catalog, &item.source, target, &mut *target_catalog, &item.target, options).map_err(CompareError::Failed)?;
            let job = super::pair::job(source, target, &prepared, mode, Arc::clone(control), 0);
            run::run(job, &|tally| each(Event::Progress(*tally))).map(|done| done.tally)
        })();
        match result {
            Err(CompareError::Cancelled) => return Err(CompareError::Cancelled),
            other => each(Event::Finished(item.index, other.map_err(|error| error.to_string()))),
        }
    }
    Ok(())
}

/// What the script of many tables is made of.
pub(in crate::app) struct ScriptJob<'a> {
    pub(in crate::app) source: &'a End,
    pub(in crate::app) target: &'a End,
    pub(in crate::app) items: &'a [Item],
    pub(in crate::app) options: &'a Options,
    pub(in crate::app) mode: Mode,
    pub(in crate::app) guard_updates: bool,
    /// Rows only in the target are deleted from it.
    pub(in crate::app) delete_extra: bool,
    pub(in crate::app) control: &'a Arc<ApplyControl>,
}

/// Bytes of statements all the sections of a script may keep in memory together; a section over its share goes to a file.
const MEMORY_BUDGET: usize = 64 * 1024 * 1024;

/// One walked pair: its statements, waiting to be written.
struct Walked {
    name: String,
    parents: Vec<String>,
    spill: Spill,
    parts: super::core::script::Parts,
}

/// Writes the script of `job` to `out` and returns what it holds. `each_table` hears (position, count) as the pairs are walked.
pub(in crate::app) fn write_script(job: &ScriptJob<'_>, out: &mut dyn std::io::Write, each_table: &(dyn Fn(usize, usize) + Sync)) -> Result<ScriptCounts, String> {
    let io = |error: std::io::Error| error.to_string();
    let mut source_catalog = job.source.access.clone().catalog(&job.source.namespace)?;
    let mut target_catalog = job.target.access.clone().catalog(&job.target.namespace)?;
    let share = (MEMORY_BUDGET / (3 * job.items.len().max(1))).max(64 * 1024);
    let parent = super::core::spill::default_parent();
    let mut skipped: Vec<(String, String)> = Vec::new();
    let mut walked: Vec<Walked> = Vec::new();
    for (position, item) in job.items.iter().enumerate() {
        each_table(position, job.items.len());
        if job.control.is_cancelled() {
            return Err(CompareError::Cancelled.to_string());
        }
        let prepared = match super::pair::prepare(job.source, &mut *source_catalog, &item.source, job.target, &mut *target_catalog, &item.target, job.options) {
            Ok(prepared) => prepared,
            Err(reason) => {
                skipped.push((item.target.clone(), reason));
                continue;
            }
        };
        // Merge first; a side that is not in the order of the key as bytes goes through Partition, from a fresh writer.
        let modes: &[Mode] = if job.mode == Mode::Auto { &[Mode::Merge, Mode::Partition] } else { std::slice::from_ref(&job.mode) };
        let mut outcome = None;
        for mode in modes {
            let spill = Spill::create(&parent).map_err(io)?;
            let streamed = (|| -> Result<(Spill, super::core::script::Parts), CompareError> {
                let mut writer = ScriptWriter::new(&prepared.mapping.plan, &prepared.setup.script_target, ScriptOptions { guard_updates: job.guard_updates }, Some(&spill)).map_err(CompareError::Failed)?.with_section_memory(share);
                let failure = std::cell::RefCell::new(None);
                let read = super::pair::job(job.source, job.target, &prepared, *mode, Arc::clone(job.control), 0);
                run::stream(
                    read,
                    *mode,
                    [true, true, job.delete_extra],
                    &mut |row| match writer.add(&row) {
                        Ok(()) => true,
                        Err(error) => {
                            *failure.borrow_mut() = Some(error.to_string());
                            false
                        }
                    },
                    &|_| {},
                )?;
                if let Some(error) = failure.into_inner() {
                    return Err(CompareError::Failed(error));
                }
                let parts = writer.into_parts().map_err(|error| CompareError::Failed(error.to_string()))?;
                Ok((spill, parts))
            })();
            match streamed {
                Err(CompareError::OrderMismatch(_)) if job.mode == Mode::Auto && *mode == Mode::Merge => continue,
                other => {
                    outcome = Some(other);
                    break;
                }
            }
        }
        match outcome {
            Some(Ok((spill, parts))) => {
                let name = item.target.clone();
                walked.push(Walked { name, parents: prepared.parents, spill, parts });
            }
            Some(Err(CompareError::Cancelled)) => return Err(CompareError::Cancelled.to_string()),
            Some(Err(error)) => skipped.push((item.target.clone(), error.to_string())),
            None => {}
        }
    }
    let mut counts = ScriptCounts::default();
    let order = parents_first(&walked.iter().map(|one| (one.name.clone(), one.parents.clone())).collect::<Vec<_>>());
    // Every name in a comment line goes through `one_line`: a line break in a name must not start a statement.
    let (source, target) = (one_line(&format!("{} \u{00B7} {}", job.source.connection_name, job.source.namespace.label())), one_line(&format!("{} \u{00B7} {}", job.target.connection_name, job.target.namespace.label())));
    writeln!(out, "-- tablex data compare ({} tables)\n-- source: {source}\n-- target: {target}", job.items.len()).map_err(io)?;
    writeln!(out, "-- the tables are written in the order of their foreign keys: deletes (children first), then updates, then inserts (parents first)").map_err(io)?;
    if job.target.kind == crate::connections::ConnectionKind::Clickhouse {
        writeln!(out, "-- ClickHouse changes rows with mutations (ALTER TABLE ... UPDATE / DELETE), which run in the background").map_err(io)?;
    }
    for (name, reason) in &skipped {
        writeln!(out, "-- {}: not compared: {}", one_line(name), one_line(reason)).map_err(io)?;
    }
    let mut emit = |statement: &super::core::script::Statement| writeln!(out, "{};", statement.sql);
    for at in order.iter().rev() {
        let one = &mut walked[*at];
        one.parts.write_deletes(&one.spill, &mut emit).map_err(io)?;
    }
    for at in &order {
        let one = &mut walked[*at];
        one.parts.write_updates(&one.spill, &mut emit).map_err(io)?;
    }
    for at in &order {
        let one = &mut walked[*at];
        one.parts.write_inserts(&one.spill, &mut emit).map_err(io)?;
        let own = &one.parts.counts;
        counts.deletes += own.deletes;
        counts.updates += own.updates;
        counts.inserts += own.inserts;
        counts.statements += own.statements;
        counts.skipped += own.skipped;
        counts.overrides_identity |= own.overrides_identity;
        for reason in &own.reasons {
            if counts.reasons.len() < 5 && !counts.reasons.contains(reason) {
                counts.reasons.push(reason.clone());
            }
        }
    }
    drop(emit);
    out.flush().map_err(io)?;
    Ok(counts)
}

/// How a pair stands once its tally is in.
pub(in crate::app) fn status_of(result: Result<Tally, String>) -> PairStatus {
    match result {
        Ok(tally) => PairStatus::of(&tally),
        Err(message) => PairStatus::Error(message),
    }
}
