//! Where the time of a query went, for the tooltip of the time in the result footer. Only what the app measures
//! itself: a stage a run has no measurement for (a driver that does not go through the SQL worker) is absent, never
//! estimated.
//!
//! The stages of a SQL run, in order:
//! * `waiting`: from the run's start until its worker began, i.e. connecting, opening the tab's own session or
//!   waiting for a free one;
//! * `server`: the driver's `open_query`, i.e. the server running the statement and the driver collecting the page
//!   of rows (the driver interface has no finer split between "until the first row" and "the rest of the page");
//! * `read`: the page's rows imported into the app (the Arrow import);
//! * `prepare`: the result turned into the grid on the app's thread.

use std::time::Duration;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueryStages {
    pub waiting: Option<Duration>,
    pub server: Option<Duration>,
    pub read: Option<Duration>,
    pub prepare: Option<Duration>,
}

/// One stage of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Waiting,
    Server,
    Read,
    Prepare,
}

impl QueryStages {
    /// The measured stages, in order.
    pub fn measured(&self) -> Vec<(Stage, Duration)> {
        [
            (Stage::Waiting, self.waiting),
            (Stage::Server, self.server),
            (Stage::Read, self.read),
            (Stage::Prepare, self.prepare),
        ]
        .into_iter()
        .filter_map(|(stage, time)| time.map(|time| (stage, time)))
        .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.measured().is_empty()
    }
}

/// `12 ms`, `0.4 ms` below a millisecond, `1.25 s` from a second: what a stage took.
pub fn duration_text(time: Duration) -> String {
    let millis = time.as_secs_f64() * 1000.0;
    if millis >= 1000.0 {
        format!("{:.2} s", millis / 1000.0)
    } else if millis >= 1.0 {
        format!("{} ms", millis.round() as u64)
    } else {
        format!("{millis:.1} ms")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_measured_stages_are_listed_in_order() {
        let stages = QueryStages {
            waiting: Some(Duration::from_millis(3)),
            server: Some(Duration::from_millis(340)),
            read: None,
            prepare: Some(Duration::from_micros(400)),
        };
        assert_eq!(
            stages.measured(),
            vec![
                (Stage::Waiting, Duration::from_millis(3)),
                (Stage::Server, Duration::from_millis(340)),
                (Stage::Prepare, Duration::from_micros(400)),
            ]
        );
        assert!(!stages.is_empty());
        assert!(QueryStages::default().is_empty());
    }

    #[test]
    fn durations_read_in_the_unit_that_fits() {
        assert_eq!(duration_text(Duration::from_micros(400)), "0.4 ms");
        assert_eq!(duration_text(Duration::from_micros(1_500)), "2 ms");
        assert_eq!(duration_text(Duration::from_millis(340)), "340 ms");
        assert_eq!(duration_text(Duration::from_millis(1_250)), "1.25 s");
    }
}
