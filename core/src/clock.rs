//! The device's clock, and the cell's clock from `Date` when the device's is
//! more than 30 seconds off. Only a signature's `created` uses the latter
//! (docs/guidelines/keys.md K1, K6).

use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::time::Instant;

mod maintenance;
mod rfc3339;
pub(crate) use maintenance::MaintenanceClock;
#[cfg(any(test, feature = "test-clock"))]
pub use maintenance::TestClock;
pub(crate) use rfc3339::{format_rfc3339, rfc3339};

pub fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

pub fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Unix-shaped outbox deadlines advance only with elapsed time in this
/// process. Only the initial anchor reads the device's wall clock.
pub(crate) struct RetryClock {
    wall_millis: u64,
    started: Instant,
}

impl RetryClock {
    pub(crate) fn new() -> Self {
        Self {
            wall_millis: unix_millis(),
            started: Instant::now(),
        }
    }

    pub(crate) fn millis(&self) -> u64 {
        self.wall_millis.saturating_add(
            self.started
                .elapsed()
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX),
        )
    }

    pub(crate) fn seconds(&self) -> u64 {
        self.millis() / 1_000
    }
}

/// The cell's clock minus the device's, kept only beyond half of K1's window,
/// or `UNKNOWN` until an answer has told it. One atomic value, so a reader
/// never sees the cell's time as known with an offset not yet stored.
pub(crate) struct Skew(AtomicI64);

/// No gap between two clocks read as `i64` from `u64` reaches it.
const UNKNOWN: i64 = i64::MIN;

/// The widest gap between the device's clock and the cell's left
/// uncorrected: within it the device keeps its own time (K1 allows 60).
pub(crate) const UNCORRECTED_SECS: i64 = 30;

impl Skew {
    pub(crate) const fn new() -> Self {
        Self(AtomicI64::new(UNKNOWN))
    }

    /// Takes the cell's time from an answer. True when the offset moved.
    pub(crate) fn observe(&self, cell: u64, device: u64) -> bool {
        let gap =
            i64::try_from(cell).unwrap_or(i64::MAX) - i64::try_from(device).unwrap_or(i64::MAX);
        let offset = if gap.abs() > UNCORRECTED_SECS { gap } else { 0 };
        let before = self.0.swap(offset, Ordering::AcqRel);
        (if before == UNKNOWN { 0 } else { before }) != offset
    }

    pub(crate) fn now(&self) -> u64 {
        unix_seconds().saturating_add_signed(self.offset().unwrap_or(0))
    }

    /// The offset in seconds, read with whether an answer of the cell has
    /// dated it yet: `None` until one has.
    pub(crate) fn offset(&self) -> Option<i64> {
        Some(self.0.load(Ordering::Acquire)).filter(|offset| *offset != UNKNOWN)
    }
}

/// The IMF-fixdate form the cell emits (RFC 9110 §5.6.7).
pub(crate) fn http_date(text: &str) -> Option<u64> {
    let mut fields = text.split(' ');
    match fields.next()? {
        "Mon," | "Tue," | "Wed," | "Thu," | "Fri," | "Sat," | "Sun," => {}
        _ => return None,
    }
    let day = digits(fields.next()?, 2)?;
    let month = match fields.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year = digits(fields.next()?, 4)?;
    let mut time = fields.next()?.split(':');
    let hour = digits(time.next()?, 2)?;
    let minute = digits(time.next()?, 2)?;
    let second = digits(time.next()?, 2)?;
    if fields.next()? != "GMT" || fields.next().is_some() || time.next().is_some() {
        return None;
    }
    civil_timestamp(year, month, day, hour, minute, second)
}

fn civil_timestamp(
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    minute: i64,
    second: i64,
) -> Option<u64> {
    if !(1..=12).contains(&month) || hour >= 24 || minute >= 60 || second >= 60 {
        return None;
    }
    let max_day = match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if !(1..=max_day).contains(&day) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    u64::try_from(days * 86_400 + hour * 3600 + minute * 60 + second).ok()
}

fn digits(text: &str, width: usize) -> Option<i64> {
    if text.len() != width || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

// Howard Hinnant's days_from_civil, with Unix epoch as day zero.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_in_era = year - era * 400;
    let march_month = if month > 2 { month - 3 } else { month + 9 };
    let day_in_year = (153 * march_month + 2) / 5 + day - 1;
    let day_in_era = year_in_era * 365 + year_in_era / 4 - year_in_era / 100 + day_in_year;
    era * 146_097 + day_in_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cells_time_is_known_only_together_with_its_offset() {
        let skew = Skew::new();
        assert_eq!(skew.offset(), None);
        // A small gap is no offset, but it still dates the clock.
        assert!(!skew.observe(1_000, 1_010));
        assert_eq!(skew.offset(), Some(0));
        assert!(skew.observe(1_400, 1_000));
        assert_eq!(skew.offset(), Some(400));

        // A reader racing the first answer sees it unknown or with its
        // offset, never known with the offset before it.
        for _ in 0..200 {
            let skew = Skew::new();
            std::thread::scope(|scope| {
                scope.spawn(|| skew.observe(1_400, 1_000));
                for _ in 0..1_000 {
                    assert!(matches!(skew.offset(), None | Some(400)));
                }
            });
            assert_eq!(skew.offset(), Some(400));
        }
    }

    #[test]
    fn an_imf_date_reads() {
        assert_eq!(
            http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(http_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(
            http_date("Tue, 29 Feb 2028 12:00:00 GMT"),
            Some(1_835_438_400)
        );
    }

    #[test]
    fn other_forms_do_not_read() {
        for date in [
            "",
            "Sunday, 06-Nov-94 08:49:37 GMT",
            "Sun Nov  6 08:49:37 1994",
            "Mon, 29 Feb 2027 12:00:00 GMT",
            "Thu, 01 Jan 1970 24:00:00 GMT",
        ] {
            assert_eq!(http_date(date), None);
        }
    }

    #[test]
    fn a_small_gap_is_not_kept() {
        let skew = Skew::new();
        assert!(!skew.observe(1000, 1030));
        assert!(!skew.observe(1030, 1000));
        assert!(skew.now().abs_diff(unix_seconds()) <= 1);
    }

    #[test]
    fn a_large_gap_is_kept_and_reported_once() {
        let skew = Skew::new();
        assert!(skew.observe(1000, 1100));
        assert!(!skew.observe(1000, 1100));
        assert!(skew.now().abs_diff(unix_seconds() - 100) <= 1);
        assert!(skew.observe(1100, 1000));
        assert!(skew.now().abs_diff(unix_seconds() + 100) <= 1);
        assert!(skew.observe(1010, 1000));
        assert!(skew.now().abs_diff(unix_seconds()) <= 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_retry_deadline_advances_with_elapsed_time() {
        let clock = RetryClock {
            wall_millis: 100_250,
            started: Instant::now(),
        };
        tokio::time::advance(std::time::Duration::from_millis(749)).await;
        assert_eq!(clock.seconds(), 100);
        tokio::time::advance(std::time::Duration::from_millis(1)).await;
        assert_eq!(clock.seconds(), 101);
    }
}
