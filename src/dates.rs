//! Days and times as this computer's clock shows them.

use jiff::tz::TimeZone;
use jiff::{Timestamp, ZonedDateTime};

pub use jiff::civil::Date;

pub fn today() -> Date {
    ZonedDateTime::now().date()
}

/// A Unix time (seconds) as local time.
pub fn local(timestamp: i64) -> Option<ZonedDateTime> {
    Some(Timestamp::from_second(timestamp).ok()?.to_zoned_datetime(TimeZone::system()))
}

pub fn local_day(timestamp: i64) -> Option<Date> {
    Some(local(timestamp)?.date())
}

/// When a local day begins (Unix seconds): midnight, or the first moment
/// there is when the clocks skip that.
pub fn day_start(day: Date) -> Option<i64> {
    Some(day.to_zoned_datetime(TimeZone::system()).ok()?.timestamp().as_second())
}

/// A transcript's `timestamp` (RFC 3339) in Unix seconds.
pub fn parse_timestamp(s: &str) -> Option<i64> {
    Some(s.parse::<Timestamp>().ok()?.as_second())
}

/// `n` days after `day` (before it, when negative).
pub fn add_days(day: Date, n: i64) -> Date {
    day.saturating_add(jiff::SignedDuration::from_secs(n.saturating_mul(86_400)))
}

/// How many days `day` is after `other`.
pub fn days_between(day: Date, other: Date) -> i64 {
    day.duration_since(other).as_hours() / 24
}

/// Local time for tests: a Unix time.
#[cfg(test)]
pub fn at(year: i16, month: i8, day: i8, hour: i8, minute: i8) -> i64 {
    let time = Date::constant(year, month, day).at(hour, minute, 0, 0);
    time.to_zoned_datetime(TimeZone::system()).unwrap().timestamp().as_second()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_as_transcripts_write_them() {
        assert_eq!(parse_timestamp("2026-11-10T11:00:00Z"), Some(1794308400));
        assert_eq!(parse_timestamp("2026-11-10T11:00:00.999Z"), Some(1794308400));
        assert_eq!(parse_timestamp("2026-11-10T12:00:00+01:00"), Some(1794308400));
        assert_eq!(parse_timestamp("2026-11-10"), None);
        assert_eq!(parse_timestamp(""), None);
    }

    #[test]
    fn days_and_their_starts() {
        let day = Date::constant(2026, 11, 10);
        let start = day_start(day).unwrap();
        assert_eq!(local_day(start), Some(day));
        assert_eq!(local_day(start - 1), Some(Date::constant(2026, 11, 9)));
        assert_eq!(add_days(day, -10), Date::constant(2026, 10, 31));
        assert_eq!(days_between(day, Date::constant(2026, 10, 31)), 10);
        assert_eq!(local_day(i64::MAX), None);
        assert!(add_days(day, i64::MIN) < day, "no overflow");
    }
}
