//! A target's real session: the SQL run's driver session (`file_run::executor`), which sends each statement exactly as written, keeps the
//! first rows of a result set and the rows a statement changed, and has the transaction statements of every dialect.

use super::runner::{Outcome, RunFailure, TargetSession, KEPT_ROWS};
use crate::app::file_run::executor::DriverExecutor;
use crate::app::file_run::run::{Executor, Failure};

pub(super) struct DriverTarget(pub(super) DriverExecutor);

fn failure(failure: Failure) -> RunFailure {
    match failure {
        Failure::Cancelled => RunFailure::Cancelled,
        Failure::Rejected(message) | Failure::Lost(message) => RunFailure::Failed(message),
        Failure::Unconfirmed(message) => RunFailure::Unconfirmed(message),
    }
}

impl TargetSession for DriverTarget {
    fn begin(&mut self) -> Result<(), RunFailure> {
        Executor::begin(&mut self.0).map_err(failure)
    }

    fn run(&mut self, sql: &str) -> Result<Outcome, RunFailure> {
        self.0.run_capturing(sql, KEPT_ROWS).map(|(grid, affected)| Outcome { grid, affected }).map_err(failure)
    }

    fn commit(&mut self) -> Result<(), String> {
        Executor::commit(&mut self.0).map_err(|failure| failure.to_string())
    }

    fn rollback(&mut self) -> bool {
        Executor::rollback(&mut self.0)
    }
}
