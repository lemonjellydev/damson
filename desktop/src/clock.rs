//! Converts UTC message timestamps to local calendar labels. Elapsed time
//! uses UTC so a time zone transition cannot change the measured interval.

use chrono::{DateTime, Datelike, NaiveDateTime, TimeZone};
use std::ops::Range;

/// Accepted Unix timestamps span calendar years 1970 through 9999 in UTC.
const POSSIBLE: Range<i64> = 0..253_402_300_800;

/// Seconds since the Unix epoch.
pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

#[derive(Clone, Copy)]
pub struct Moment {
    utc: i64,
    local: NaiveDateTime,
}

impl Moment {
    /// Return `None` for timestamps outside the supported display range.
    pub fn new(zone: &impl TimeZone, at: i64) -> Option<Self> {
        // Bound the timestamp before applying a potentially overflowing local offset.
        let utc = DateTime::from_timestamp(at, 0).filter(|_| POSSIBLE.contains(&at))?;
        Some(Self {
            utc: at,
            local: utc.with_timezone(zone).naive_local(),
        })
    }

    pub fn is_same_day(self, other: Self) -> bool {
        self.local.date() == other.local.date()
    }

    /// Negative if the clock was set back in between.
    pub fn seconds_since(self, earlier: Self) -> i64 {
        self.utc - earlier.utc
    }

    #[cfg(target_os = "macos")]
    pub fn profile_date(self) -> String {
        self.local.format("%b %-d, %Y %H:%M").to_string()
    }

    pub fn time(self) -> String {
        self.local.format("%-I:%M %p").to_string()
    }

    /// "Today", "Yesterday", a weekday within the last week, or the date.
    pub fn day(self, now: Option<Self>) -> String {
        let day = self.local.date();
        let today = now.map(|n| n.local.date());
        let format = match today.map(|today| (today - day).num_days()) {
            Some(0) => return "Today".into(),
            Some(1) => return "Yesterday".into(),
            Some(2..=6) => "%A",
            _ if today.is_some_and(|today| today.year() == day.year()) => "%B %-d",
            _ => "%B %-d, %Y",
        };
        day.format(format).to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{FixedOffset, Utc};

    const DAY: i64 = 24 * 3600;
    /// December 24, 2026, 8:50 PM UTC, a Thursday.
    const NOW: i64 = 1_798_145_400;

    fn at(zone: &impl TimeZone, at: i64) -> Moment {
        Moment::new(zone, at).unwrap()
    }

    fn day(zone: &impl TimeZone, then: i64) -> String {
        at(zone, then).day(Moment::new(zone, NOW))
    }

    fn hours(count: i32) -> FixedOffset {
        FixedOffset::east_opt(count * 3600).unwrap()
    }

    #[test]
    fn days_are_named_by_distance() {
        assert_eq!(day(&Utc, NOW), "Today");
        assert_eq!(day(&Utc, NOW - DAY), "Yesterday");
        assert_eq!(day(&Utc, NOW - 3 * DAY), "Monday");
        assert_eq!(day(&Utc, NOW - 7 * DAY), "December 17");
        assert_eq!(day(&Utc, NOW - 365 * DAY), "December 24, 2025");
        // Out-of-range timestamps must not produce misleading labels.
        assert_eq!(day(&Utc, NOW + 2 * DAY), "December 26");
        assert_eq!(at(&Utc, NOW).day(None), "December 24, 2026");
    }

    #[test]
    fn midnight_belongs_to_the_local_day() {
        let east = hours(5);
        assert_eq!(at(&Utc, NOW).time(), "8:50 PM");
        assert_eq!(at(&east, NOW).time(), "1:50 AM");
        // The same UTC interval can cross midnight in only one of the two zones.
        assert_eq!(day(&Utc, NOW - 2 * 3600), "Today");
        assert_eq!(day(&east, NOW - 2 * 3600), "Yesterday");
    }

    #[test]
    fn midnight_and_noon() {
        assert_eq!(at(&Utc, 0).time(), "12:00 AM");
        assert_eq!(at(&Utc, 12 * 3600 + 300).time(), "12:05 PM");
    }

    #[test]
    fn impossible_times_are_unknown_in_every_time_zone() {
        let farthest = [
            DateTime::<Utc>::MIN_UTC.timestamp(),
            DateTime::<Utc>::MAX_UTC.timestamp(),
        ];
        let outside = [i64::MIN, i64::MAX, -1, POSSIBLE.end];
        for zone in [hours(-23), hours(-1), hours(0), hours(1), hours(23)] {
            for then in outside.into_iter().chain(farthest) {
                assert!(Moment::new(&zone, then).is_none(), "{then}");
            }
            let (first, last) = (at(&zone, 0), at(&zone, POSSIBLE.end - 1));
            assert_eq!(last.seconds_since(first), POSSIBLE.end - 1);
            assert!(!first.is_same_day(last));
            assert!(!last.day(Some(first)).is_empty() && !first.time().is_empty());
        }
        // Use the system time zone for the desktop display.
        for then in outside.into_iter().chain(farthest) {
            assert!(Moment::new(&chrono::Local, then).is_none());
        }
        at(&chrono::Local, 0);
        at(&chrono::Local, POSSIBLE.end - 1);
    }
}
