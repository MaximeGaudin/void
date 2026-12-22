//! Calendar date/time arguments, parsed by [`crate::commands::time_args`].

use crate::commands::time_args::{self, CALENDAR_DEFAULT_TIME};

/// Parse a date/time in local time and return RFC 3339 with the local
/// offset. A day without a time means 00:00. Formats: see
/// [`void_core::time::parse_instant`].
pub(super) fn normalize_datetime(s: &str, flag: &str) -> anyhow::Result<String> {
    let instant = time_args::instant(s, CALENDAR_DEFAULT_TIME, flag)?;
    Ok(time_args::to_local_rfc3339(instant))
}

/// `--day`: `YYYY-MM-DD`, `today`, `tomorrow`, `yesterday` (local).
pub(crate) fn parse_day_spec(spec: &str) -> anyhow::Result<chrono::NaiveDate> {
    time_args::local_day(spec, "--day")
}

/// Start of a local day (or an exact instant), for range lower bounds.
/// `None` when the input does not parse.
pub(crate) fn parse_date_to_ts_local(date: &str) -> Option<i64> {
    time_args::range_start(date, "date").ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Local, NaiveDate, Timelike};

    #[test]
    fn parse_day_spec_keywords_and_iso() {
        let today = Local::now().date_naive();
        assert_eq!(parse_day_spec("today").unwrap(), today);
        assert_eq!(
            parse_day_spec("Tomorrow").unwrap(),
            today + Duration::days(1)
        );
        assert_eq!(
            parse_day_spec("YESTERDAY").unwrap(),
            today - Duration::days(1)
        );
        assert_eq!(
            parse_day_spec("2026-06-15").unwrap(),
            NaiveDate::from_ymd_opt(2026, 6, 15).unwrap()
        );
        assert!(parse_day_spec("not-a-date").is_err());
        assert!(parse_day_spec("2026-13-01").is_err());
    }

    #[test]
    fn parse_date_to_ts_local_is_local_midnight() {
        let ts = parse_date_to_ts_local("2026-06-15").unwrap();
        let local_midnight = NaiveDate::from_ymd_opt(2026, 6, 15)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_local_timezone(Local)
            .unwrap()
            .timestamp();
        assert_eq!(ts, local_midnight);
        assert!(parse_date_to_ts_local("2026-13-45").is_none());
    }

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
