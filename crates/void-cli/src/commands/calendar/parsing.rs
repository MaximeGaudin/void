//! Calendar date/time arguments, parsed by [`crate::commands::time_args`].

use crate::commands::time_args::{self, CALENDAR_DEFAULT_TIME};

/// Parse a date/time in local time and return RFC 3339 with the local
/// offset. A day without a time means 00:00. Formats: see
/// [`void_core::time::parse_instant`].
pub(super) fn normalize_datetime(s: &str, flag: &str) -> anyhow::Result<String> {
    let instant = time_args::instant(s, CALENDAR_DEFAULT_TIME, flag)?;
    Ok(time_args::to_local_rfc3339(instant))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Timelike;

    #[test]
    fn normalize_keeps_explicit_offsets() {
        let result = normalize_datetime("2026-03-31T17:00:00Z", "--start").unwrap();
        let parsed = chrono::DateTime::parse_from_rfc3339(&result).unwrap();
        assert_eq!(parsed.timestamp(), 1_774_976_400);
    }

    #[test]
    fn normalize_local_forms_keep_the_wall_clock_time() {
        for input in [
            "2026-03-31T17:00:00",
            "2026-03-31T17:00",
            "2026-03-31 17:00:00",
            "2026-03-31 17:00",
        ] {
            let result = normalize_datetime(input, "--start").unwrap();
            let parsed = chrono::DateTime::parse_from_rfc3339(&result).unwrap();
            assert_eq!(parsed.naive_local().hour(), 17, "{input}");
            assert_eq!(parsed.naive_local().minute(), 0, "{input}");
        }
    }

    #[test]
    fn normalize_date_only_is_midnight_and_keywords_work() {
        let result = normalize_datetime("2026-03-31", "--start").unwrap();
        let parsed = chrono::DateTime::parse_from_rfc3339(&result).unwrap();
        assert_eq!(parsed.naive_local().hour(), 0);
        assert!(normalize_datetime("tomorrow 14:00", "--start").is_ok());
    }

    #[test]
    fn normalize_rejects_garbage() {
        assert!(normalize_datetime("not-a-date", "--start").is_err());
        assert!(normalize_datetime("", "--start").is_err());
        assert!(normalize_datetime("March 31, 2026", "--start").is_err());
    }
}
