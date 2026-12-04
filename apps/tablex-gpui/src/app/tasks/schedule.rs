//! When a task runs: the schedule of a task and the arithmetic that says when it is next due. No window, no
//! clock and no time zone of its own: the zone is a trait (the system's in the app, one with a daylight
//! saving rule in the tests) and "now" is an argument, so every case is a unit test.
//!
//! Times are Unix seconds. A schedule is *local time* for a time of day ("daily at 09:00"), and absolute for
//! an interval ("every 30 minutes" is 1800 seconds after the last run, a change of clock or none).
//!
//! Daylight saving: a time of day that does not exist that day (the hour skipped in spring) runs one hour
//! later, at the first time that does; a time that exists twice (the hour repeated in autumn) runs at its
//! first occurrence, once.

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike};
use serde_json::{json, Map, Value};

/// The most days looked ahead for a time of day (a week and a day for the daylight saving shift).
const LOOK_AHEAD_DAYS: i64 = 8;

/// What a local date and time is on the clock of a zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum Resolved {
    /// The time was skipped (spring forward).
    Gap,
    One(i64),
    /// The time came twice (fall back): the first and the second.
    Twice(i64, i64),
}

/// A time zone, as much of it as scheduling needs.
pub(in crate::app) trait Zone {
    /// The clock of the zone at `unix`.
    fn local(&self, unix: i64) -> NaiveDateTime;
    /// The instants at which the clock of the zone reads `local`.
    fn resolve(&self, local: NaiveDateTime) -> Resolved;
}

/// The machine's time zone.
pub(in crate::app) struct System;

impl Zone for System {
    fn local(&self, unix: i64) -> NaiveDateTime {
        chrono::Local.timestamp_opt(unix, 0).single().map_or_else(|| chrono::DateTime::from_timestamp(unix, 0).unwrap_or_default().naive_utc(), |time| time.naive_local())
    }

    fn resolve(&self, local: NaiveDateTime) -> Resolved {
        match chrono::Local.from_local_datetime(&local) {
            chrono::LocalResult::None => Resolved::Gap,
            chrono::LocalResult::Single(time) => Resolved::One(time.timestamp()),
            chrono::LocalResult::Ambiguous(first, second) => Resolved::Twice(first.timestamp(), second.timestamp()),
        }
    }
}

/// The days of the week a weekly schedule runs on, Monday as bit 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(in crate::app) struct Days(pub(in crate::app) u8);

impl Days {
    pub(in crate::app) const ALL: Self = Self(0b111_1111);
    pub(in crate::app) const WEEKDAYS: Self = Self(0b001_1111);

    pub(in crate::app) fn has(self, day: usize) -> bool {
        self.0 & (1 << day) != 0
    }

    pub(in crate::app) fn toggled(self, day: usize) -> Self {
        Self(self.0 ^ (1 << day))
    }

    pub(in crate::app) fn is_empty(self) -> bool {
        self.0 & Self::ALL.0 == 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(in crate::app) enum Schedule {
    /// Runs when the user says so.
    #[default]
    Manual,
    /// Every `minutes` minutes after the last run.
    Every { minutes: u32 },
    Daily { hour: u32, minute: u32 },
    Weekly { days: Days, hour: u32, minute: u32 },
}

impl Schedule {
    pub(in crate::app) fn is_scheduled(&self) -> bool {
        !matches!(self, Self::Manual)
    }

    /// Whether the schedule can run: an interval of at least a minute, a time of the day, a weekly one on a day.
    pub(in crate::app) fn is_valid(&self) -> bool {
        match *self {
            Self::Manual => true,
            Self::Every { minutes } => minutes >= 1,
            Self::Daily { hour, minute } => hour < 24 && minute < 60,
            Self::Weekly { days, hour, minute } => !days.is_empty() && hour < 24 && minute < 60,
        }
    }

    /// The versioned JSON of the schedule, over `previous` (the JSON it was read from) so keys this build does not
    /// know stay.
    pub(in crate::app) fn to_json(self, previous: Option<&str>) -> String {
        let mut object = previous.and_then(|text| serde_json::from_str::<Map<String, Value>>(text).ok()).unwrap_or_default();
        for key in ["kind", "minutes", "time", "days"] {
            object.remove(key);
        }
        object.insert("v".into(), json!(1));
        let time = |hour: u32, minute: u32| json!(format!("{hour:02}:{minute:02}"));
        match self {
            Self::Manual => {
                object.insert("kind".into(), json!("manual"));
            }
            Self::Every { minutes } => {
                object.insert("kind".into(), json!("every"));
                object.insert("minutes".into(), json!(minutes));
            }
            Self::Daily { hour, minute } => {
                object.insert("kind".into(), json!("daily"));
                object.insert("time".into(), time(hour, minute));
            }
            Self::Weekly { days, hour, minute } => {
                object.insert("kind".into(), json!("weekly"));
                object.insert("time".into(), time(hour, minute));
                object.insert("days".into(), json!((0..7).filter(|day| days.has(*day)).map(|day| day + 1).collect::<Vec<_>>()));
            }
        }
        Value::Object(object).to_string()
    }

    /// The schedule in `text`; a schedule this build cannot read (a kind of a newer one) is manual, and the stored
    /// JSON is left alone until the user edits the task.
    pub(in crate::app) fn from_json(text: &str) -> Self {
        let Ok(object) = serde_json::from_str::<Map<String, Value>>(text) else { return Self::Manual };
        let time = || {
            let text = object.get("time")?.as_str()?;
            let time = NaiveTime::parse_from_str(text, "%H:%M").ok()?;
            Some((time.hour(), time.minute()))
        };
        let schedule = match object.get("kind").and_then(Value::as_str) {
            Some("every") => object.get("minutes").and_then(Value::as_u64).map(|minutes| Self::Every { minutes: minutes.min(u32::MAX as u64) as u32 }),
            Some("daily") => time().map(|(hour, minute)| Self::Daily { hour, minute }),
            Some("weekly") => time().map(|(hour, minute)| {
                let days = object.get("days").and_then(Value::as_array).map_or(0, |days| days.iter().filter_map(Value::as_u64).filter(|day| (1..=7).contains(day)).fold(0u8, |bits, day| bits | 1 << (day - 1)));
                Self::Weekly { days: Days(days), hour, minute }
            }),
            _ => None,
        };
        schedule.filter(Self::is_valid).unwrap_or_default()
    }
}

/// The first time after `after` the schedule runs; `None` for a manual one.
pub(in crate::app) fn next_after(schedule: &Schedule, after: i64, zone: &dyn Zone) -> Option<i64> {
    let (days, hour, minute) = match *schedule {
        Schedule::Manual => return None,
        Schedule::Every { minutes } => return Some(after.saturating_add(i64::from(minutes.max(1)) * 60)),
        Schedule::Daily { hour, minute } => (Days::ALL, hour, minute),
        Schedule::Weekly { days, hour, minute } => (days, hour, minute),
    };
    if days.is_empty() {
        return None;
    }
    let first: NaiveDate = zone.local(after).date();
    (0..=LOOK_AHEAD_DAYS).find_map(|offset| {
        let date = first + Duration::days(offset);
        if !days.has(date.weekday().num_days_from_monday() as usize) {
            return None;
        }
        let local = date.and_hms_opt(hour, minute, 0)?;
        let at = match zone.resolve(local) {
            Resolved::One(at) | Resolved::Twice(at, _) => at,
            // The hour that was skipped: the same reading an hour on.
            Resolved::Gap => match zone.resolve(local + Duration::hours(1)) {
                Resolved::One(at) | Resolved::Twice(at, _) => at,
                Resolved::Gap => return None,
            },
        };
        (at > after).then_some(at)
    })
}

/// A task as the scheduler sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::app) struct Entry {
    pub(in crate::app) id: String,
    pub(in crate::app) schedule: Schedule,
    pub(in crate::app) enabled: bool,
    /// The time the next run counts from: the last run's start, or the start of the app for a task that does not
    /// run missed runs.
    pub(in crate::app) anchor: i64,
}

impl Entry {
    pub(in crate::app) fn next_due(&self, zone: &dyn Zone) -> Option<i64> {
        self.enabled.then(|| next_after(&self.schedule, self.anchor, zone)).flatten()
    }
}

/// Where the next run of a task counts from when the app starts: a task that runs missed runs counts from its
/// last run (or from when it was saved, if that is later), so a run that fell due while the app was closed is
/// due now; any other counts from now, so it only runs at the times that follow.
pub(in crate::app) fn start_anchor(run_missed: bool, last_run: Option<i64>, saved_at: i64, now: i64) -> i64 {
    if run_missed {
        last_run.unwrap_or(saved_at).max(saved_at).min(now)
    } else {
        now
    }
}

/// The tasks whose time has come at `now`, in the order given.
pub(in crate::app) fn due<'a>(entries: &'a [Entry], now: i64, zone: &dyn Zone) -> Vec<&'a Entry> {
    entries.iter().filter(|entry| entry.next_due(zone).is_some_and(|at| at <= now)).collect()
}

/// The soonest time any task is due.
pub(in crate::app) fn next_wake(entries: &[Entry], zone: &dyn Zone) -> Option<i64> {
    entries.iter().filter_map(|entry| entry.next_due(zone)).min()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A zone at UTC+0 that moves its clock an hour forward in `[spring, autumn)`: the local hour after `spring`
    /// that was 02:00-03:00 does not exist, and the one before `autumn` (02:00-03:00) happens twice.
    struct Dst {
        spring: i64,
        autumn: i64,
    }

    impl Dst {
        fn offset(&self, unix: i64) -> i64 {
            if (self.spring..self.autumn).contains(&unix) { 3600 } else { 0 }
        }
    }

    impl Zone for Dst {
        fn local(&self, unix: i64) -> NaiveDateTime {
            chrono::DateTime::from_timestamp(unix + self.offset(unix), 0).unwrap().naive_utc()
        }

        fn resolve(&self, local: NaiveDateTime) -> Resolved {
            let seconds = local.and_utc().timestamp();
            let mut found: Vec<i64> = [0, 3600].into_iter().map(|offset| seconds - offset).filter(|unix| self.offset(*unix) == seconds - unix).collect();
            found.sort_unstable();
            match found.as_slice() {
                [] => Resolved::Gap,
                [one] => Resolved::One(*one),
                [first, second, ..] => Resolved::Twice(*first, *second),
            }
        }
    }

    fn utc(y: i32, m: u32, d: u32, h: u32, min: u32) -> i64 {
        NaiveDate::from_ymd_opt(y, m, d).unwrap().and_hms_opt(h, min, 0).unwrap().and_utc().timestamp()
    }

    /// Spring forward on 2026-03-08 at 02:00, fall back on 2026-11-01 at 02:00 (standard time).
    fn zone() -> Dst {
        Dst { spring: utc(2026, 3, 8, 2, 0), autumn: utc(2026, 11, 1, 1, 0) }
    }

    fn daily(hour: u32, minute: u32) -> Schedule {
        Schedule::Daily { hour, minute }
    }

    #[test]
    fn a_manual_schedule_never_comes_due_and_an_interval_counts_from_the_last_run() {
        assert_eq!(next_after(&Schedule::Manual, 100, &System), None);
        assert_eq!(next_after(&Schedule::Every { minutes: 90 }, 1000, &zone()), Some(1000 + 5400));
        let across = utc(2026, 3, 8, 1, 30);
        assert_eq!(next_after(&Schedule::Every { minutes: 60 }, across, &zone()), Some(across + 3600), "an interval is absolute: the clock change does not matter");
    }

    #[test]
    fn a_daily_run_is_at_the_time_of_the_day_today_or_tomorrow() {
        let zone = zone();
        assert_eq!(next_after(&daily(9, 0), utc(2026, 1, 5, 8, 0), &zone), Some(utc(2026, 1, 5, 9, 0)));
        assert_eq!(next_after(&daily(9, 0), utc(2026, 1, 5, 9, 0), &zone), Some(utc(2026, 1, 6, 9, 0)), "the run that just ran is not due again");
        assert_eq!(next_after(&daily(9, 0), utc(2026, 1, 5, 23, 59), &zone), Some(utc(2026, 1, 6, 9, 0)));
    }

    #[test]
    fn a_weekly_run_is_on_the_chosen_days_only() {
        let zone = zone();
        let monday_wednesday_friday = Schedule::Weekly { days: Days(0b001_0101), hour: 9, minute: 30 };
        // 2026-05-05 is a Tuesday.
        assert_eq!(next_after(&monday_wednesday_friday, utc(2026, 1, 6, 12, 0), &zone), Some(utc(2026, 1, 7, 9, 30)));
        assert_eq!(next_after(&monday_wednesday_friday, utc(2026, 1, 7, 9, 30), &zone), Some(utc(2026, 1, 9, 9, 30)));
        assert_eq!(next_after(&monday_wednesday_friday, utc(2026, 1, 9, 9, 30), &zone), Some(utc(2026, 1, 12, 9, 30)), "the next Monday");
        let sunday_only = Schedule::Weekly { days: Days(0b100_0000), hour: 0, minute: 0 };
        assert_eq!(next_after(&sunday_only, utc(2026, 1, 11, 0, 0), &zone), Some(utc(2026, 1, 18, 0, 0)), "a week later, not the same instant");
        assert_eq!(next_after(&Schedule::Weekly { days: Days(0), hour: 9, minute: 0 }, 0, &zone), None, "no day, no run");
    }

    #[test]
    fn a_time_the_clock_skips_runs_an_hour_later_and_the_next_day_is_back_on_time() {
        let zone = zone();
        let before = utc(2026, 3, 8, 0, 0);
        // 02:30 does not exist on 2026-03-08: the clock goes from 01:59 to 03:00. 03:30 local is 02:30 UTC.
        let skipped = next_after(&daily(2, 30), before, &zone).unwrap();
        assert_eq!(skipped, utc(2026, 3, 8, 2, 30));
        assert_eq!(zone.local(skipped).time(), NaiveTime::from_hms_opt(3, 30, 0).unwrap());
        // The day after, 02:30 exists again (and the clock is an hour ahead: 01:30 UTC).
        let after = next_after(&daily(2, 30), skipped, &zone).unwrap();
        assert_eq!(zone.local(after).date(), NaiveDate::from_ymd_opt(2026, 3, 9).unwrap());
        assert_eq!(zone.local(after).time(), NaiveTime::from_hms_opt(2, 30, 0).unwrap());
    }

    #[test]
    fn a_time_the_clock_repeats_runs_once_at_its_first_occurrence() {
        let zone = zone();
        // On 2026-11-01 the clock goes from 02:00 back to 01:00 at 01:00 UTC: 01:30 happens at 00:30 and 01:30 UTC.
        let first = next_after(&daily(1, 30), utc(2026, 11, 1, 0, 0), &zone).unwrap();
        assert_eq!(first, utc(2026, 11, 1, 0, 30));
        let next = next_after(&daily(1, 30), first, &zone).unwrap();
        assert_eq!(zone.local(next).date(), NaiveDate::from_ymd_opt(2026, 11, 2).unwrap(), "not the second 01:30 of the same day");
        assert_eq!(zone.local(next).time(), NaiveTime::from_hms_opt(1, 30, 0).unwrap());
    }

    #[test]
    fn what_fell_due_while_the_app_was_closed_runs_once_only_when_the_task_says_so() {
        let zone = zone();
        let (last_run, now) = (utc(2026, 1, 5, 9, 0), utc(2026, 1, 10, 12, 0));
        let entry = |run_missed: bool| Entry {
            id: "t".into(),
            schedule: daily(9, 0),
            enabled: true,
            anchor: start_anchor(run_missed, Some(last_run), utc(2026, 1, 2, 0, 0), now),
        };
        let catches_up = entry(true);
        assert_eq!(due(std::slice::from_ref(&catches_up), now, &zone).len(), 1, "days were missed: one run is due, not one per day");
        let after_it_ran = Entry { anchor: now, ..catches_up };
        assert!(due(std::slice::from_ref(&after_it_ran), now, &zone).is_empty(), "once started, the next is tomorrow");
        assert_eq!(after_it_ran.next_due(&zone), Some(utc(2026, 1, 11, 9, 0)));
        let skips = entry(false);
        assert!(due(std::slice::from_ref(&skips), now, &zone).is_empty());
        assert_eq!(skips.next_due(&zone), Some(utc(2026, 1, 11, 9, 0)), "the run of the days the app was closed is dropped");
    }

    #[test]
    fn a_task_saved_after_its_last_run_counts_from_when_it_was_saved_and_never_from_the_future() {
        assert_eq!(start_anchor(true, Some(100), 500, 1000), 500);
        assert_eq!(start_anchor(true, None, 500, 1000), 500);
        assert_eq!(start_anchor(true, Some(5000), 500, 1000), 1000, "a clock set back does not push the run away");
        assert_eq!(start_anchor(false, Some(100), 500, 1000), 1000);
    }

    #[test]
    fn a_disabled_task_is_neither_due_nor_waited_for_and_the_wake_is_the_soonest_run() {
        let zone = zone();
        let now = utc(2026, 1, 5, 12, 0);
        let entry = |id: &str, schedule, enabled| Entry { id: id.into(), schedule, enabled, anchor: now - 600 };
        let entries = [entry("off", Schedule::Every { minutes: 1 }, false), entry("hour", Schedule::Every { minutes: 60 }, true), entry("manual", Schedule::Manual, true), entry("soon", Schedule::Every { minutes: 20 }, true)];
        assert!(due(&entries, now, &zone).is_empty());
        assert_eq!(next_wake(&entries, &zone), Some(now - 600 + 1200));
        let later = now + 1200;
        assert_eq!(due(&entries, later, &zone).iter().map(|entry| entry.id.as_str()).collect::<Vec<_>>(), ["soon"]);
        assert_eq!(next_wake(&entries[..1], &zone), None);
    }

    #[test]
    fn a_schedule_round_trips_through_its_json_and_keeps_the_keys_it_does_not_know() {
        for schedule in [Schedule::Manual, Schedule::Every { minutes: 15 }, daily(7, 5), Schedule::Weekly { days: Days::WEEKDAYS, hour: 23, minute: 59 }] {
            assert_eq!(Schedule::from_json(&schedule.to_json(None)), schedule);
        }
        let stored = r#"{"v":1,"kind":"daily","time":"06:30","jitter":{"seconds":4}}"#;
        let edited = Schedule::Every { minutes: 5 }.to_json(Some(stored));
        let value: Value = serde_json::from_str(&edited).unwrap();
        assert_eq!(value["jitter"]["seconds"], 4, "an unknown key of a newer build stays");
        assert!(value.get("time").is_none() && value["kind"] == "every" && value["minutes"] == 5);
        assert_eq!(Schedule::from_json(stored), daily(6, 30));
        assert_eq!(Schedule::from_json(r#"{"v":2,"kind":"lunar"}"#), Schedule::Manual, "a kind of a newer build is not run by guessing");
        assert_eq!(Schedule::from_json("not json"), Schedule::Manual);
        assert_eq!(Schedule::from_json(r#"{"kind":"every","minutes":0}"#), Schedule::Manual, "an interval of no time is not a schedule");
        assert_eq!(Schedule::from_json(r#"{"kind":"weekly","time":"09:00","days":[]}"#), Schedule::Manual);
    }
}
