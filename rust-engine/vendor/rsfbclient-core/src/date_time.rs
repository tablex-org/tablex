//! Dates and times as the server stores them.
//!
//! A `DATE` is a count of days since 17 November 1858 (day 0 of the Modified Julian Day numbering,
//! which the Firebird documentation gives as the base date); a `TIME` is a count of 1/10000 of a
//! second since midnight, so a day has 864 000 000 of them. A `TIMESTAMP` is both. A value the
//! calendar of `chrono` cannot hold (a corrupt reply, or a date far outside the years 262 000 BC to
//! AD 262 000) is an error, never a panic.

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, Timelike};

use crate::{
    error::{err_column_null, err_type_conv},
    ibase, Column, ColumnToVal, FbError, IntoParam, SqlType,
};

/// Nanoseconds in one unit of a stored time.
const NANOS_PER_UNIT: u32 = 1_000_000_000 / ibase::ISC_TIME_SECONDS_PRECISION;
/// Units of a stored time in a day.
const UNITS_PER_DAY: u32 = 86_400 * ibase::ISC_TIME_SECONDS_PRECISION;

/// The day a stored date counts from: 17 November 1858.
fn base_date() -> NaiveDate {
    NaiveDate::from_ymd_opt(1858, 11, 17).expect("17 November 1858 is a date")
}

/// The date `date` days after (or, if negative, before) 17 November 1858.
pub fn decode_date(date: ibase::ISC_DATE) -> Result<NaiveDate, FbError> {
    base_date()
        .checked_add_signed(Duration::days(i64::from(date)))
        .ok_or_else(|| FbError::Other(format!("the date {date} days from 1858-11-17 is out of range")))
}

/// The stored form of a date: the days from 17 November 1858 to it.
pub fn encode_date(date: NaiveDate) -> ibase::ISC_DATE {
    date.signed_duration_since(base_date()).num_days() as ibase::ISC_DATE
}

/// The time of day of a stored time.
pub fn decode_time(time: ibase::ISC_TIME) -> Result<NaiveTime, FbError> {
    if time >= UNITS_PER_DAY {
        return Err(FbError::Other(format!("the time {time} is past the end of a day")));
    }
    let seconds = time / ibase::ISC_TIME_SECONDS_PRECISION;
    let units = time % ibase::ISC_TIME_SECONDS_PRECISION;
    NaiveTime::from_num_seconds_from_midnight_opt(seconds, units * NANOS_PER_UNIT)
        .ok_or_else(|| FbError::Other(format!("the time {time} is not a time of day")))
}

/// The stored form of a time of day; a finer fraction than 1/10000 s is cut off.
pub fn encode_time(time: chrono::NaiveTime) -> ibase::ISC_TIME {
    // A leap second carries a nanosecond field of a billion or more: it is the last unit of its second.
    let nanos = time.nanosecond().min(999_999_999);
    time.num_seconds_from_midnight() * ibase::ISC_TIME_SECONDS_PRECISION + nanos / NANOS_PER_UNIT
}

/// The date and time of a stored timestamp.
pub fn decode_timestamp(ts: ibase::ISC_TIMESTAMP) -> Result<NaiveDateTime, FbError> {
    Ok(decode_date(ts.timestamp_date)?.and_time(decode_time(ts.timestamp_time)?))
}

/// The stored form of a date and time.
pub fn encode_timestamp(dt: NaiveDateTime) -> ibase::ISC_TIMESTAMP {
    ibase::ISC_TIMESTAMP {
        timestamp_date: encode_date(dt.date()),
        timestamp_time: encode_time(dt.time()),
    }
}

impl IntoParam for NaiveDateTime {
    fn into_param(self) -> SqlType {
        SqlType::Timestamp(self)
    }
}

impl IntoParam for NaiveDate {
    fn into_param(self) -> SqlType {
        // Mimics firebird conversion
        self.and_time(NaiveTime::MIN).into_param()
    }
}

impl IntoParam for NaiveTime {
    fn into_param(self) -> SqlType {
        // Mimics firebird conversion
        chrono::Utc::now().date_naive().and_time(self).into_param()
    }
}

impl ColumnToVal<chrono::NaiveDate> for Column {
    fn to_val(self) -> Result<chrono::NaiveDate, FbError> {
        match self.value {
            SqlType::Timestamp(ts) => Ok(ts.date()),

            SqlType::Null => Err(err_column_null("NaiveDate")),

            col => err_type_conv(col, "NaiveDate"),
        }
    }
}

impl ColumnToVal<chrono::NaiveTime> for Column {
    fn to_val(self) -> Result<chrono::NaiveTime, FbError> {
        match self.value {
            SqlType::Timestamp(ts) => Ok(ts.time()),
            SqlType::Time(time) => Ok(time),

            SqlType::Null => Err(err_column_null("NaiveTime")),

            col => err_type_conv(col, "NaiveTime"),
        }
    }
}

impl ColumnToVal<chrono::NaiveDateTime> for Column {
    fn to_val(self) -> Result<chrono::NaiveDateTime, FbError> {
        match self.value {
            SqlType::Timestamp(ts) => Ok(ts),

            SqlType::Null => Err(err_column_null("NaiveDateTime")),

            col => err_type_conv(col, "NaiveDateTime"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    #[test]
    fn dates_are_days_from_17_november_1858() {
        // The base day and its neighbours.
        assert_eq!(encode_date(date(1858, 11, 17)), 0);
        assert_eq!(encode_date(date(1858, 11, 18)), 1);
        assert_eq!(encode_date(date(1858, 11, 16)), -1);
        // Known values: the Unix epoch is day 40587 of the Modified Julian Day numbering, and
        // 2000-01-01 is day 51544.
        assert_eq!(encode_date(date(1970, 1, 1)), 40587);
        assert_eq!(encode_date(date(2000, 1, 1)), 51544);
        // The first day of the Gregorian calendar of chrono, and a leap day.
        assert_eq!(encode_date(date(1, 1, 1)), -678_575);
        assert_eq!(encode_date(date(2024, 2, 29)), 60369);
        for days in [-678_575, -1, 0, 1, 40587, 51544, 60369, 2_973_483] {
            assert_eq!(encode_date(decode_date(days).unwrap()), days);
        }
        assert_eq!(decode_date(2_973_483).unwrap(), date(9999, 12, 31));
        assert_eq!(decode_date(51544).unwrap(), date(2000, 1, 1));
    }

    #[test]
    fn a_date_the_calendar_cannot_hold_is_an_error() {
        assert!(decode_date(i32::MAX).is_err());
        assert!(decode_date(i32::MIN).is_err());
    }

    #[test]
    fn times_are_ten_thousandths_of_a_second_from_midnight() {
        let at = |h, m, s, nano| NaiveTime::from_hms_nano_opt(h, m, s, nano).unwrap();
        assert_eq!(encode_time(at(0, 0, 0, 0)), 0);
        assert_eq!(encode_time(at(0, 0, 1, 0)), 10_000);
        assert_eq!(encode_time(at(23, 59, 59, 999_900_000)), 863_999_999);
        // Finer than a unit is cut off.
        assert_eq!(encode_time(at(0, 0, 0, 199_999)), 1);
        assert_eq!(decode_time(863_999_999).unwrap(), at(23, 59, 59, 999_900_000));
        assert_eq!(decode_time(123_456_789).unwrap(), at(3, 25, 45, 678_900_000));
        // A leap second is the last unit of its second.
        assert_eq!(encode_time(at(23, 59, 59, 1_500_000_000)), 863_999_999);
    }

    #[test]
    fn a_time_past_the_end_of_the_day_is_an_error() {
        assert!(decode_time(864_000_000).is_err());
        assert!(decode_time(u32::MAX).is_err());
        assert!(decode_timestamp(ibase::ISC_TIMESTAMP {
            timestamp_date: i32::MAX,
            timestamp_time: 0
        })
        .is_err());
    }

    #[test]
    fn a_timestamp_round_trips() {
        let value = date(2026, 12, 10).and_hms_nano_opt(23, 59, 59, 123_400_000).unwrap();
        assert_eq!(decode_timestamp(encode_timestamp(value)).unwrap(), value);
    }
}
