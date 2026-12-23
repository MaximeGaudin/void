//! Dates and times typed on the command line.
//!
//! Every time-valued flag (`snooze --until`, `send/reply --at`,
//! `slack schedule --at`, `calendar --start/--end/--day/--from/--to`,
//! `messages --since/--until`, `archive --before`) goes through
//! [`void_core::time`], in the user's local time zone. Only the time of day
//! used for a date without a time differs from one flag to the next.

use chrono::{DateTime, Local, NaiveDate, NaiveTime, TimeZone, Utc};
use void_core::time::{parse_instant, parse_local_date, start_of_local_day, TimeParseError};

/// `snooze --until 2026-12-24` wakes up at 08:00.
pub const SNOOZE_DEFAULT_TIME: NaiveTime = hour(8);
/// `send --at 2026-12-24` posts at 09:00.
pub const SCHEDULE_DEFAULT_TIME: NaiveTime = hour(9);
/// `calendar create --start 2026-12-24` starts at 00:00.
pub const CALENDAR_DEFAULT_TIME: NaiveTime = NaiveTime::MIN;

/// Snoozes and scheduled messages further ahead than this are refused:
/// such a value is a typo (or milliseconds), never a real plan.
const MAX_YEARS_AHEAD: i64 = 5;

const fn hour(h: u32) -> NaiveTime {
    match NaiveTime::from_hms_opt(h, 0, 0) {
        Some(t) => t,
        None => panic!("invalid hour"),
    }
}

fn flag_error(flag: &str, e: TimeParseError) -> anyhow::Error {
    anyhow::anyhow!("invalid {flag}: {e}")
}

/// Parse a point in time in local time (see [`parse_instant`] for the formats).
pub fn instant(input: &str, default_time: NaiveTime, flag: &str) -> anyhow::Result<DateTime<Utc>> {
    instant_at(input, &Local::now(), default_time, flag)
}

pub fn instant_at<Tz: TimeZone>(
    input: &str,
    now: &DateTime<Tz>,
    default_time: NaiveTime,
    flag: &str,
) -> anyhow::Result<DateTime<Utc>> {
    parse_instant(input, now, default_time).map_err(|e| flag_error(flag, e))
}

/// A point in time that must be in the future and at most five years away
/// (snooze wake-up, scheduled send). Returns a Unix timestamp.
pub fn future_instant(input: &str, default_time: NaiveTime, flag: &str) -> anyhow::Result<i64> {
    future_instant_at(input, &Local::now(), default_time, flag)
}

pub fn future_instant_at<Tz: TimeZone>(
    input: &str,
    now: &DateTime<Tz>,
    default_time: NaiveTime,
    flag: &str,
) -> anyhow::Result<i64> {
    let ts = instant_at(input, now, default_time, flag)?.timestamp();
    let now_ts = now.timestamp();
    if ts <= now_ts {
        anyhow::bail!("{flag} '{input}' is in the past");
    }
    if ts - now_ts > MAX_YEARS_AHEAD * 366 * 86_400 {
        anyhow::bail!("{flag} '{input}' is more than {MAX_YEARS_AHEAD} years ahead");
    }
    Ok(ts)
}

/// Calendar day (`YYYY-MM-DD`, `today`, `tomorrow`, `yesterday`) in local time.
pub fn local_day_at<Tz: TimeZone>(
    input: &str,
    now: &DateTime<Tz>,
    flag: &str,
) -> anyhow::Result<NaiveDate> {
    parse_local_date(input, now).map_err(|e| flag_error(flag, e))
}

/// `[start, end)` of a local calendar day, as Unix timestamps.
pub fn day_bounds<Tz: TimeZone>(tz: &Tz, date: NaiveDate) -> anyhow::Result<(i64, i64)> {
    let next = date
        .succ_opt()
        .ok_or_else(|| anyhow::anyhow!("date {date} is out of range"))?;
    let start = start_of_local_day(tz, date).map_err(|e| anyhow::anyhow!("{e}"))?;
    let end = start_of_local_day(tz, next).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok((start.timestamp(), end.timestamp()))
}

/// Lower bound of a range (`--from`, `--since`, `--before`): a day means
/// the start of that local day, anything else is the instant it names.
pub fn range_start(input: &str, flag: &str) -> anyhow::Result<i64> {
    range_start_at(input, &Local::now(), flag)
}

pub fn range_start_at<Tz: TimeZone>(
    input: &str,
    now: &DateTime<Tz>,
    flag: &str,
) -> anyhow::Result<i64> {
    match parse_local_date(input, now) {
        Ok(date) => Ok(day_bounds(&now.timezone(), date)?.0),
        Err(_) => Ok(instant_at(input, now, NaiveTime::MIN, flag)?.timestamp()),
    }
}

/// Exclusive upper bound of a range (`--to`, `--until`): a day is
/// inclusive (the bound is the start of the next local day), anything else
/// is the instant it names.
pub fn range_end(input: &str, flag: &str) -> anyhow::Result<i64> {
    range_end_at(input, &Local::now(), flag)
}

pub fn range_end_at<Tz: TimeZone>(
    input: &str,
    now: &DateTime<Tz>,
    flag: &str,
) -> anyhow::Result<i64> {
    match parse_local_date(input, now) {
        Ok(date) => Ok(day_bounds(&now.timezone(), date)?.1),
        Err(_) => Ok(instant_at(input, now, NaiveTime::MIN, flag)?.timestamp()),
    }
}

/// `[start, end)` shown by `void calendar`, as Unix timestamps.
///
/// - `--day D`: that local day.
/// - `--from` / `--to`: days are inclusive (`--from D --to D` is day D).
/// - `--from` alone: that day (or 24 hours from an exact time).
/// - `--to` alone: from the start of today.
/// - neither: today.
///
/// An empty or reversed range is an error.
pub fn calendar_window_at<Tz: TimeZone>(
    day: Option<&str>,
    from: Option<&str>,
    to: Option<&str>,
    now: &DateTime<Tz>,
) -> anyhow::Result<(i64, i64)> {
    let tz = now.timezone();
    if let Some(day) = day {
        return day_bounds(&tz, local_day_at(day, now, "--day")?);
    }
    let today = day_bounds(&tz, now.naive_local().date())?;
    let start = match from {
        Some(f) => range_start_at(f, now, "--from")?,
        None => today.0,
    };
    let end = match (from, to) {
        (_, Some(t)) => range_end_at(t, now, "--to")?,
        (Some(f), None) => {
            let end = range_end_at(f, now, "--from")?;
            if end > start {
                end
            } else {
                start + 86_400
            }
        }
        (None, None) => today.1,
    };
    if end <= start {
        anyhow::bail!("--to is before --from: the range is empty");
    }
    Ok((start, end))
}

/// RFC 3339 in the local offset, for APIs that take a date-time string.
pub fn to_local_rfc3339(instant: DateTime<Utc>) -> String {
    instant
        .with_timezone(&Local)
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// clap `value_parser` for a point in time: rejects text that matches no
/// format (exit code 2), keeps the text as typed. Whether a valid time is
/// acceptable (in the future, …) is checked when the command runs.
pub fn instant_arg(s: &str) -> Result<String, String> {
    parse_instant(s, &Local::now(), NaiveTime::MIN)
        .map(|_| s.to_string())
        .map_err(|e| e.to_string())
}

/// clap `value_parser` for a range bound: a day or a point in time.
pub fn bound_arg(s: &str) -> Result<String, String> {
    let now = Local::now();
    if parse_local_date(s, &now).is_ok() {
        return Ok(s.to_string());
    }
    instant_arg(s)
}

/// clap `value_parser` for a calendar day.
pub fn day_arg(s: &str) -> Result<String, String> {
    parse_local_date(s, &Local::now())
        .map(|_| s.to_string())
        .map_err(|e| e.to_string())
}

/// Unix timestamp as RFC 3339 in the local offset.
pub fn ts_to_local_rfc3339(ts: i64) -> anyhow::Result<String> {
    let instant = DateTime::<Utc>::from_timestamp(ts, 0)
        .ok_or_else(|| anyhow::anyhow!("timestamp {ts} is out of range"))?;
    Ok(to_local_rfc3339(instant))
}

/// Replace the value of each `(flag, value)` in `args`, in both the
/// `--flag value` and `--flag=value` forms.
///
/// Used before proxying a command to a remote store: local times are
/// resolved on the client, whose time zone the remote host may not share,
/// and forwarded as absolute values.
pub fn rewrite_flag_values(args: &[String], values: &[(&str, String)]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if let Some((flag, value)) = values.iter().find(|(flag, _)| arg == flag) {
            out.push(flag.to_string());
            if iter.next().is_some() {
                out.push(value.clone());
            }
            continue;
        }
        let inline = values.iter().find(|(flag, _)| {
            arg.strip_prefix(flag)
                .is_some_and(|rest| rest.starts_with('='))
        });
        match inline {
            Some((flag, value)) => out.push(format!("{flag}={value}")),
            None => out.push(arg.clone()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    /// Wednesday 2026-12-23 10:30 at UTC+1.
    fn now() -> DateTime<FixedOffset> {
        FixedOffset::east_opt(3600)
            .unwrap()
            .with_ymd_and_hms(2026, 12, 23, 10, 30, 0)
            .unwrap()
    }

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
        FixedOffset::east_opt(3600)
            .unwrap()
            .with_ymd_and_hms(y, mo, d, h, mi, 0)
            .unwrap()
            .timestamp()
    }

    #[test]
    fn each_flag_keeps_its_default_time_of_day() {
        let until = future_instant_at("2026-12-24", &now(), SNOOZE_DEFAULT_TIME, "--until");
        assert_eq!(until.unwrap(), at(2026, 12, 24, 8, 0));
        let send_at = future_instant_at("2026-12-24", &now(), SCHEDULE_DEFAULT_TIME, "--at");
        assert_eq!(send_at.unwrap(), at(2026, 12, 24, 9, 0));
        let start = instant_at("2026-12-24", &now(), CALENDAR_DEFAULT_TIME, "--start");
        assert_eq!(start.unwrap().timestamp(), at(2026, 12, 24, 0, 0));
    }

    #[test]
    fn every_flag_accepts_the_same_formats() {
        for input in ["tomorrow", "fri 9:00", "3h", "2026-12-24T09:00", "17:00"] {
            assert!(
                future_instant_at(input, &now(), SCHEDULE_DEFAULT_TIME, "--at").is_ok(),
                "--at {input}"
            );
            assert!(
                future_instant_at(input, &now(), SNOOZE_DEFAULT_TIME, "--until").is_ok(),
                "--until {input}"
            );
            assert!(
                instant_at(input, &now(), CALENDAR_DEFAULT_TIME, "--start").is_ok(),
                "--start {input}"
            );
        }
    }

    #[test]
    fn past_and_far_future_are_refused_for_future_flags() {
        let err = future_instant_at("09:00", &now(), SCHEDULE_DEFAULT_TIME, "--at").unwrap_err();
        assert!(err.to_string().contains("in the past"), "{err}");
        let err =
            future_instant_at("2040-01-01", &now(), SNOOZE_DEFAULT_TIME, "--until").unwrap_err();
        assert!(err.to_string().contains("years ahead"), "{err}");
    }

    #[test]
    fn huge_values_are_errors_not_panics() {
        for input in ["99999999999999999d", "9223372036854775807", "1798000000000"] {
            assert!(
                future_instant_at(input, &now(), SNOOZE_DEFAULT_TIME, "--until").is_err(),
                "{input}"
            );
        }
    }

    #[test]
    fn errors_name_the_flag() {
        let err = instant_at("garbage", &now(), CALENDAR_DEFAULT_TIME, "--start").unwrap_err();
        assert!(err.to_string().starts_with("invalid --start"), "{err}");
    }

    #[test]
    fn range_bounds_treat_days_as_whole_local_days() {
        assert_eq!(
            range_start_at("2026-12-22", &now(), "--from").unwrap(),
            at(2026, 12, 22, 0, 0)
        );
        assert_eq!(
            range_end_at("2026-12-22", &now(), "--to").unwrap(),
            at(2026, 12, 23, 0, 0)
        );
        assert_eq!(
            range_end_at("today", &now(), "--to").unwrap(),
            at(2026, 12, 24, 0, 0)
        );
        // An instant is used as is.
        assert_eq!(
            range_end_at("2026-12-22 15:00", &now(), "--to").unwrap(),
            at(2026, 12, 22, 15, 0)
        );
        let ts = at(2026, 12, 22, 7, 0);
        assert_eq!(
            range_start_at(&ts.to_string(), &now(), "--from").unwrap(),
            ts
        );
    }

    #[test]
    fn rewrite_flag_values_handles_both_forms_and_leaves_the_rest() {
        let args: Vec<String> = [
            "send",
            "--at",
            "14:00",
            "--to=x",
            "--start=tomorrow",
            "--atx",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let out = rewrite_flag_values(
            &args,
            &[("--at", "1700000000".into()), ("--start", "S".into())],
        );
        assert_eq!(
            out,
            ["send", "--at", "1700000000", "--to=x", "--start=S", "--atx"]
        );
    }

    #[test]
    fn calendar_window_days_are_inclusive() {
        let w = |day, from, to| calendar_window_at(day, from, to, &now());
        let day = |d| (at(2026, 12, d, 0, 0), at(2026, 12, d + 1, 0, 0));
        assert_eq!(w(None, None, None).unwrap(), day(23));
        assert_eq!(w(Some("2026-12-24"), None, None).unwrap(), day(24));
        // A single-day range is that day; --to includes its own day.
        assert_eq!(
            w(None, Some("2026-12-30"), Some("2026-12-30")).unwrap(),
            day(30)
        );
        assert_eq!(
            w(None, Some("2026-12-29"), Some("2026-12-30")).unwrap(),
            (day(29).0, day(30).1)
        );
        // --from alone is that day, even in the future.
        assert_eq!(w(None, Some("2026-12-30"), None).unwrap(), day(30));
        // --to alone starts today.
        assert_eq!(
            w(None, None, Some("2026-12-30")).unwrap(),
            (day(23).0, day(30).1)
        );
        assert!(w(None, Some("2026-12-30"), Some("2026-12-29")).is_err());
        assert!(w(None, Some("10/01/2027"), None).is_err());
    }

    #[test]
    fn clap_value_parsers_reject_garbage_and_keep_valid_text() {
        assert_eq!(instant_arg("tomorrow 9:00").unwrap(), "tomorrow 9:00");
        assert!(instant_arg("garbage").is_err());
        assert_eq!(bound_arg("2026-12-22").unwrap(), "2026-12-22");
        assert_eq!(bound_arg("yesterday").unwrap(), "yesterday");
        assert!(bound_arg("2026-13-45").is_err());
        assert!(bound_arg("10/01/2027").is_err());
        assert_eq!(day_arg("today").unwrap(), "today");
        assert!(day_arg("3h").is_err());
    }

    #[test]
    fn range_bounds_reject_garbage() {
        assert!(range_start_at("garbage", &now(), "--since").is_err());
        assert!(range_end_at("2026-13-45", &now(), "--to").is_err());
        assert!(range_start_at("10/01/2027", &now(), "--from").is_err());
    }
}
