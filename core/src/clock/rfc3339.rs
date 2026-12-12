//! Parse the cell's UTC, whole-second timestamps (docs/guidelines/keys.md K8).

use super::{civil_timestamp, digits};

/// The exact RFC 3339 subset the cell emits: `YYYY-MM-DDTHH:MM:SSZ`.
pub(crate) fn rfc3339(text: &str) -> Option<u64> {
    let [
        _,
        _,
        _,
        _,
        b'-',
        _,
        _,
        b'-',
        _,
        _,
        b'T',
        _,
        _,
        b':',
        _,
        _,
        b':',
        _,
        _,
        b'Z',
    ] = text.as_bytes()
    else {
        return None;
    };
    civil_timestamp(
        digits(text.get(..4)?, 4)?,
        digits(text.get(5..7)?, 2)?,
        digits(text.get(8..10)?, 2)?,
        digits(text.get(11..13)?, 2)?,
        digits(text.get(14..16)?, 2)?,
        digits(text.get(17..19)?, 2)?,
    )
}

pub(crate) fn format_rfc3339(seconds: u64) -> Option<String> {
    // Inverse of days_from_civil, on the same whole-second UTC domain.
    let days = i64::try_from(seconds / 86_400).ok()? + 719_468;
    let era = days / 146_097;
    let remainder = days % 146_097;
    let year_in_era =
        (remainder - remainder / 1_460 + remainder / 36_524 - remainder / 146_096) / 365;
    let doy = remainder - (365 * year_in_era + year_in_era / 4 - year_in_era / 100);
    let march_month = (5 * doy + 2) / 153;
    let day = doy - (153 * march_month + 2) / 5 + 1;
    let month = if march_month < 10 {
        march_month + 3
    } else {
        march_month - 9
    };
    let year = era * 400 + year_in_era + i64::from(month <= 2);
    if year > 9_999 {
        return None;
    }
    let (hour, minute, second) = ((seconds / 3_600) % 24, (seconds / 60) % 60, seconds % 60);
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_reads_cell_time_and_checks_calendar_and_wire_form() {
        assert_eq!(rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(rfc3339("2000-02-29T12:34:56Z"), Some(951_827_696));
        for invalid in [
            "1969-12-31T23:59:59Z",
            "2026-02-29T00:00:00Z",
            "2026-00-01T00:00:00Z",
            "2026-13-01T00:00:00Z",
            "2026-12-00T00:00:00Z",
            "2026-12-01T24:00:00Z",
            "2026-12-01T00:60:00Z",
            "2026-12-01T00:00:60Z",
            "2026-12-01T00:00:00+00:00",
            "2026-12-01T00:00:00.0Z",
            "2026-12-01T00:00:00z",
        ] {
            assert_eq!(rfc3339(invalid), None, "accepted {invalid}");
        }
    }

    #[test]
    fn token_expiry_round_trips_leap_days_and_midnight() {
        for date in [
            "1970-01-01T00:00:00Z",
            "2000-02-29T12:34:56Z",
            "2100-03-01T00:00:00Z",
        ] {
            assert_eq!(
                rfc3339(date).and_then(format_rfc3339).as_deref(),
                Some(date)
            );
        }
        assert!(format_rfc3339(u64::MAX).is_none());
    }
}
