//! Running a [`Planned`] change-set and reporting what happened (no GPUI, no
//! driver): the caller supplies a [`StatementRunner`] that sends one statement
//! to the connection and waits for it.
//!
//! A dialect with transactional DDL runs the statements between `BEGIN` and
//! `COMMIT` and rolls everything back on the first error. The others run
//! statement by statement and stop at the first error; what ran stays applied
//! and the [`Outcome`] says exactly which statements those were.

use super::{Planned, Step};

/// Sends one statement and waits for it. The error is the database's message.
pub trait StatementRunner {
    fn run(&mut self, sql: &str) -> Result<(), String>;

    /// [`Self::run`] of a statement whose rows are counted: the rows the server says it changed (`None`: it does not say).
    fn run_counted(&mut self, sql: &str) -> Result<Option<u64>, String> {
        self.run(sql).map(|()| None)
    }

    /// Runs `COMMIT` / `ROLLBACK`: unlike [`Self::run`] it is not refused after a cancel.
    fn finish(&mut self, sql: &str) -> Result<(), String> {
        self.run(sql)
    }

    /// The user asked to stop.
    fn cancelled(&self) -> bool {
        false
    }
}

/// The statement that stopped the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// Index into the steps.
    pub step: usize,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// Steps that ran and are still applied (empty after a rollback).
    pub applied: Vec<usize>,
    pub failed: Option<Failure>,
    pub transactional: bool,
    /// The transaction was rolled back (so nothing is applied).
    pub rolled_back: bool,
    /// The rollback itself failed: the connection may still hold an open transaction.
    pub rollback_error: Option<String>,
    /// The run was stopped by the user.
    pub cancelled: bool,
    /// Statements that changed another number of rows than they must (an update guarded by the old values that found its row
    /// changed, a delete of a row that went). Any makes the whole run fail and roll back: the target ends up as the source or as it was.
    pub short: Vec<Short>,
    /// The first this many statements were committed before the rest ran (see [`Planned::commit_before_step`]): a failure takes
    /// back what ran after them only.
    pub committed: usize,
}

/// Statements of a row sync that are listed in a report, and after which a run stops looking for more.
const SHORT_SHOWN: usize = 5;

/// A statement of a row sync that changed another number of rows than it must (fewer: a row went or is not as compared; more: a key
/// that is not unique).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Short {
    /// Index into the steps.
    pub step: usize,
    pub expected: u64,
    pub changed: u64,
}

impl Outcome {
    pub fn succeeded(&self) -> bool {
        self.failed.is_none()
    }

    /// Indices of the changes whose statements all ran (and stayed applied).
    pub fn completed_changes(&self, planned: &Planned) -> Vec<usize> {
        let steps = planned.steps();
        let step_ran = |change: usize| {
            let own: Vec<usize> = steps.iter().enumerate().filter(|(_, s)| s.change == change).map(|(i, _)| i).collect();
            !own.is_empty() && own.iter().all(|i| self.applied.contains(i))
        };
        // A change that needs no statement (nothing to do) is done with a run that succeeded.
        let nothing_to_do = |entry: &super::Entry| entry.statements.as_ref().is_ok_and(Vec::is_empty);
        let mut done: Vec<usize> = planned
            .entries
            .iter()
            .filter(|entry| entry.folded_into.is_none() && entry.statements.is_ok())
            .filter(|entry| if nothing_to_do(entry) { self.succeeded() } else { step_ran(entry.change) })
            .map(|entry| entry.change)
            .collect();
        // A folded change (a foreign key inside CREATE TABLE) is done with its host.
        let folded: Vec<usize> = planned
            .entries
            .iter()
            .filter(|entry| entry.folded_into.is_some_and(|host| done.contains(&host)))
            .map(|entry| entry.change)
            .collect();
        done.extend(folded);
        done.sort_unstable();
        done
    }

    /// Changes some but not all of whose statements ran (a database without
    /// transactional DDL stopped in the middle of a change that needs several).
    pub fn partial_changes(&self, planned: &Planned) -> Vec<usize> {
        let steps = planned.steps();
        planned
            .entries
            .iter()
            .filter(|entry| entry.folded_into.is_none())
            .filter(|entry| {
                let own: Vec<usize> = steps.iter().enumerate().filter(|(_, s)| s.change == entry.change).map(|(i, _)| i).collect();
                let ran = own.iter().filter(|i| self.applied.contains(i)).count();
                ran > 0 && ran < own.len()
            })
            .map(|entry| entry.change)
            .collect()
    }

    /// A message for the user: what ran, what failed, what is left.
    pub fn report(&self, steps: &[Step]) -> String {
        let total = steps.len();
        let Some(failure) = &self.failed else {
            return format!("Applied {total} {}.", if total == 1 { "statement" } else { "statements" });
        };
        // A row sync that found rows not as they were compared writes nothing: the rows to run are the ones that were compared.
        if !self.short.is_empty() && !self.cancelled {
            let lines: Vec<String> = self
                .short
                .iter()
                .take(SHORT_SHOWN)
                .map(|short| format!("  {}. changed {} of {} {}: {}", short.step + 1, short.changed, short.expected, if short.expected == 1 { "row" } else { "rows" }, steps.get(short.step).map_or("", |step| step.sql.as_str()).lines().next().unwrap_or("")))
                .collect();
            let tail = if let (true, Some(error)) = (self.transactional, &self.rollback_error) {
                format!("The rollback failed ({error}): the transaction may still be open on the server, so what ran is not known. Check the connection before trying again.")
            } else if self.transactional {
                "The transaction was rolled back: nothing was written, the target is as it was.".to_owned()
            } else {
                format!("This table cannot roll back: the {} statement(s) that ran stay applied.", self.applied.len())
            };
            // A real error of the server after a stale statement is told first: it is what stopped the run.
            let error = if self.short.iter().any(|short| short.step == failure.step) {
                String::new()
            } else {
                format!("Statement {} of {total} failed: {}\n{}\n", failure.step + 1, failure.message, steps.get(failure.step).map_or("", |step| step.sql.as_str()))
            };
            // The run stops looking after the fifth: there may be more.
            let count = if self.short.len() >= SHORT_SHOWN { format!("At least {SHORT_SHOWN}") } else { self.short.len().to_string() };
            return format!(
                "{error}{count} statement{} changed a different number of rows than {} should have: the rows are no longer as they were compared (or went). {tail} Compare again.\n{}",
                if self.short.len() == 1 { "" } else { "s" },
                if self.short.len() == 1 { "it" } else { "they" },
                lines.join("\n")
            );
        }
        if self.cancelled {
            let ran = if let (true, Some(error)) = (self.transactional, &self.rollback_error) {
                format!("The rollback failed ({error}): the transaction may still be open on the server, so what ran is not known. Check the connection before trying again.")
            } else if self.transactional {
                "The transaction was rolled back: nothing was applied.".to_owned()
            } else if self.applied.is_empty() {
                "Nothing had run yet.".to_owned()
            } else {
                let ran: Vec<String> = self
                    .applied
                    .iter()
                    .map(|&i| format!("  {}. {}", i + 1, steps.get(i).map_or("", |step| step.sql.as_str()).lines().next().unwrap_or("")))
                    .collect();
                format!("This database cannot roll DDL back. These {} statement(s) ran and stay applied:\n{}", self.applied.len(), ran.join("\n"))
            };
            return format!("Cancelled. {ran}");
        }
        let sql = steps.get(failure.step).map_or("", |step| step.sql.as_str());
        // Sent, and no answer said whether it took effect: not a failure, and not "nothing was applied".
        if let Some(message) = unconfirmed(&failure.message) {
            let before = if self.applied.is_empty() { String::new() } else { format!("The {} statement(s) before it ran. ", self.applied.len()) };
            return format!("Statement {} of {total} was sent, and the server did not say whether it was applied: {message}\n{sql}\n{before}Look at the database before you run anything again.", failure.step + 1);
        }
        let head = format!("Statement {} of {total} failed: {}\n{sql}", failure.step + 1, plain_message(&failure.message));
        if self.transactional {
            let tail = match (&self.rollback_error, self.rolled_back) {
                (Some(error), _) => format!("The rollback failed too ({error}); check the connection for an open transaction."),
                (None, true) if self.committed > 0 => format!(
                    "The rows were rolled back. The first {} statement(s) were committed before them and stay applied.",
                    self.committed
                ),
                (None, true) => "The transaction was rolled back: nothing was applied.".to_owned(),
                (None, false) => "Nothing was applied.".to_owned(),
            };
            format!("{head}\n{tail}")
        } else if self.applied.is_empty() {
            format!("{head}\nNothing was applied.")
        } else {
            let ran: Vec<String> = self
                .applied
                .iter()
                .map(|&i| format!("  {}. {}", i + 1, steps.get(i).map_or("", |step| step.sql.as_str()).lines().next().unwrap_or("")))
                .collect();
            format!(
                "{head}\nThis database cannot roll DDL back. These {} statement(s) ran and stay applied:\n{}\nThe remaining statements were not run.",
                self.applied.len(),
                ran.join("\n")
            )
        }
    }
}

/// The driver's words of an answer that leaves a write unknown (`<area>.commit_unknown`); `None` for any other message.
fn unconfirmed(message: &str) -> Option<&str> {
    let rejection = crate::error_log::DriverRejection::parse(message).filter(|rejection| crate::sessions::is_commit_unknown_code(rejection.code))?;
    let code = rejection.code;
    Some(message.split_once(code).map_or(message, |(_, after)| after.trim_start_matches([':', ' '])))
}

/// `message`, with what Spanner says of a commit too large put as what to do about it: it empties a table in one transaction.
fn plain_message(message: &str) -> std::borrow::Cow<'_, str> {
    if message.contains("too many mutations") {
        return "Spanner runs a statement as one transaction, which holds at most 80,000 changes (rows and their index entries): nothing was changed. Delete the rows in parts, with a WHERE that keeps each part small.".into();
    }
    message.into()
}

#[cfg(test)]
/// Runs `planned`'s statements. Returns the outcome; an unexecutable plan
/// (a change that could not become SQL) runs nothing.
pub fn apply<R: StatementRunner + ?Sized>(planned: &Planned, runner: &mut R) -> Outcome {
    match apply_checked(planned, runner, |_: &mut R| Ok::<(), std::convert::Infallible>(())) {
        Ok(outcome) => outcome,
        Err(never) => match never {},
    }
}

/// [`apply`], with `check` run on the session once it is set up (inside the
/// transaction where there is one) and before the first statement. A check
/// that fails stops the run with nothing applied (the transaction is rolled
/// back) and its error is returned: the caller re-reads the catalog there, so
/// what it saw is what the transaction then changes.
pub fn apply_checked<R: StatementRunner + ?Sized, E>(
    planned: &Planned,
    runner: &mut R,
    check: impl FnOnce(&mut R) -> Result<(), E>,
) -> Result<Outcome, E> {
    // The statements are only borrowed: a statement that carries a password is not copied here.
    let steps: Vec<&str> = planned.entries.iter().flat_map(|entry| entry.statements.iter().flatten().map(String::as_str)).collect();
    // The rows each statement must change (0: no count to hold it to).
    let expected: Vec<u64> = planned.entries.iter().flat_map(|entry| (0..entry.statements.iter().flatten().count()).map(|at| entry.expected.get(at).copied().unwrap_or(0))).collect();
    let transactional = planned.transactional;
    let mut outcome =
        Outcome { applied: Vec::new(), failed: None, transactional, rolled_back: false, rollback_error: None, cancelled: false, short: Vec::new(), committed: 0 };
    if !planned.executable() {
        outcome.failed = Some(Failure { step: 0, message: "The change-set has changes that cannot be turned into SQL.".into() });
        return Ok(outcome);
    }
    if steps.is_empty() {
        check(runner)?;
        return Ok(outcome);
    }
    // Session settings (lock wait) before the transaction, `SET LOCAL` ones inside it.
    for sql in &planned.setup.before {
        if let Err(message) = runner.run(sql) {
            outcome.failed = Some(Failure { step: 0, message: format!("could not prepare the session ({sql}): {message}") });
            outcome.cancelled = runner.cancelled();
            return Ok(outcome);
        }
    }
    if transactional {
        if let Err(message) = runner.run(planned.begin) {
            outcome.failed = Some(Failure { step: 0, message: format!("could not start a transaction: {message}") });
            outcome.cancelled = runner.cancelled();
            return Ok(outcome);
        }
        for sql in &planned.setup.in_transaction {
            if let Err(message) = runner.run(sql) {
                outcome.failed = Some(Failure { step: 0, message: format!("could not prepare the transaction ({sql}): {message}") });
                let _ = runner.finish(planned.rollback);
                outcome.rolled_back = true;
                outcome.cancelled = runner.cancelled();
                return Ok(outcome);
            }
        }
    }
    if let Err(error) = check(runner) {
        if transactional {
            let _ = runner.finish(planned.rollback);
        }
        return Err(error);
    }
    for (index, sql) in steps.iter().enumerate() {
        // The structure the rows go to is committed first: the server does not take rows for a table of a transaction still open.
        if transactional && planned.commit_before_step == Some(index) {
            let committed = runner.finish("COMMIT");
            if committed.is_ok() {
                outcome.committed = index;
            }
            let restarted = committed.and_then(|()| runner.run(planned.begin)).and_then(|()| planned.setup.in_transaction.iter().try_for_each(|sql| runner.run(sql)));
            if let Err(message) = restarted {
                outcome.failed = Some(Failure { step: index, message: format!("could not commit the structure before the rows: {message}") });
                break;
            }
        }
        match runner.run_counted(sql) {
            Ok(changed) => {
                outcome.applied.push(index);
                if let (Some(changed), expected) = (changed, expected[index]) {
                    if expected > 0 && changed != expected {
                        outcome.short.push(Short { step: index, expected, changed });
                        // In a transaction the first few are enough to say what is stale: nothing is written either way. Where
                        // the statements cannot be taken back, every one that runs is a row written to a table that is not as
                        // compared: stop at the first.
                        if outcome.short.len() >= if transactional { SHORT_SHOWN } else { 1 } {
                            break;
                        }
                    }
                }
            }
            Err(message) => {
                outcome.failed = Some(Failure { step: index, message });
                break;
            }
        }
    }
    if let (None, Some(first)) = (&outcome.failed, outcome.short.first()) {
        let message = format!("changed {} of {} {}: the rows are no longer as they were compared", first.changed, first.expected, if first.expected == 1 { "row" } else { "rows" });
        outcome.failed = Some(Failure { step: first.step, message });
    }
    outcome.cancelled = outcome.failed.is_some() && runner.cancelled();
    if transactional {
        let finish = if outcome.failed.is_none() { "COMMIT" } else { planned.rollback };
        match runner.finish(finish) {
            Ok(()) if outcome.failed.is_some() => {
                outcome.applied.truncate(outcome.committed);
                outcome.rolled_back = true;
            }
            Ok(()) => {}
            Err(message) if outcome.failed.is_some() => {
                // Whatever the connection still holds is unknown.
                outcome.applied.truncate(outcome.committed);
                outcome.rollback_error = Some(message);
            }
            Err(message) => {
                // The commit failed: the database rolls the transaction back, but try anyway.
                let _ = runner.finish(planned.rollback);
                outcome.failed = Some(Failure { step: steps.len().saturating_sub(1), message: format!("COMMIT failed: {message}") });
                outcome.applied.truncate(outcome.committed);
                outcome.rolled_back = true;
            }
        }
    }
    Ok(outcome)
}

#[cfg(test)]
mod report_tests {
    use super::*;

    fn failed(message: &str) -> String {
        let outcome = Outcome { applied: Vec::new(), failed: Some(Failure { step: 0, message: message.into() }), transactional: false, rolled_back: false, rollback_error: None, cancelled: false, short: Vec::new(), committed: 0 };
        outcome.report(&[Step { change: 0, sql: "DELETE FROM `t` WHERE true".into() }])
    }

    #[test]
    fn a_statement_with_no_answer_is_not_said_to_have_failed_and_a_commit_too_large_says_what_to_do() {
        let unknown = failed("driver rejected the request: query.commit_unknown: Connection reset by peer (os error 104)");
        assert!(unknown.contains("did not say whether") && unknown.contains("reset by peer") && !unknown.contains("failed") && !unknown.contains("Nothing was applied"), "{unknown}");
        let large = failed("driver rejected the request: query.failed: The transaction contains too many mutations. Insert and update operations count with the multiplicity of the number of columns they affect.");
        assert!(large.contains("80,000") && large.contains("WHERE"), "{large}");
        assert!(failed("driver rejected the request: query.failed: no such table").contains("Statement 1 of 1 failed: "));
    }
}
