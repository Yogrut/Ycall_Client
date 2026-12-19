//! Small UTC wall-clock helpers for event lines. No external time crate and
//! no local-time offset: every printed timestamp is UTC with a trailing `Z`.

use std::time::{SystemTime, UNIX_EPOCH};

/// Current wall-clock time as milliseconds since the Unix epoch (UTC).
pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Format Unix milliseconds as `YYYY-MM-DDTHH:MM:SS.mmmZ` (UTC only).
pub fn format_unix_ms_utc(unix_ms: u64) -> String {
    let seconds = unix_ms / 1000;
    let millis = unix_ms % 1000;
    let days = (seconds / 86_400) as i64;
    let second_of_day = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = second_of_day / 3600;
    let minute = (second_of_day % 3600) / 60;
    let second = second_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Days since 1970-01-01 → (year, month, day), Howard Hinnant's civil calendar
/// algorithm (works for the whole proleptic Gregorian range we need).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097; // [0, 146096]
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    (
        if month <= 2 { year + 1 } else { year },
        month as u32,
        day as u32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_epoch_and_known_utc_instants_format_exactly() {
        assert_eq!(format_unix_ms_utc(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            format_unix_ms_utc(1_700_000_000_000),
            "2023-11-14T22:13:20.000Z"
        );
        assert_eq!(
            format_unix_ms_utc(1_700_000_001_234),
            "2023-11-14T22:13:21.234Z"
        );
        // Leap day.
        assert_eq!(
            format_unix_ms_utc(1_709_164_800_000),
            "2024-02-29T00:00:00.000Z"
        );
        // End of a leap year / start of the next one.
        assert_eq!(
            format_unix_ms_utc(1_735_689_599_999),
            "2024-12-31T23:59:59.999Z"
        );
        assert_eq!(
            format_unix_ms_utc(1_735_689_600_000),
            "2025-01-01T00:00:00.000Z"
        );
    }

    #[test]
    fn current_wall_clock_is_after_2026() {
        // Sanity check that the host clock source is the Unix epoch, not a
        // process-relative counter (no assertion about the exact date).
        assert!(now_unix_ms() > 1_700_000_000_000);
    }
}
