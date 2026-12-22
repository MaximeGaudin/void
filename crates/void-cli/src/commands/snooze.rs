//! `void snooze` / `void unsnooze`: hide inbox items until a given time.

use chrono::{
    DateTime, Datelike, Duration, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Weekday,
};
use clap::Args;
use tracing::debug;

use crate::service::writes;

/// Time of day used when `--until` names a day without a time.
const DEFAULT_WAKE_HOUR: u32 = 8;

#[derive(Debug, Args)]
pub struct SnoozeArgs {
    /// Message IDs to snooze (one or more). Each one takes its thread or
    /// context group with it, as `void archive` does.
    #[arg(required_unless_present = "list")]
    pub message_ids: Vec<String>,

    /// When the messages come back to the inbox, in local time:
    /// `HH:MM`, `YYYY-MM-DD HH:MM`, `YYYY-MM-DD`, a Unix timestamp,
    /// `tomorrow`, a weekday (`monday`, `next fri`), optionally followed by
    /// `HH:MM`, or a duration (`30m`, `3h`, `2d`, `1w`). Days without a time
    /// wake up at 08:00.
    #[arg(long, required_unless_present = "list")]
    pub until: Option<String>,

    /// List snoozed messages instead of snoozing (JSON)
    #[arg(long, conflicts_with_all = ["message_ids", "until"])]
    pub list: bool,
}

#[derive(Debug, Args)]
pub struct UnsnoozeArgs {
    /// Message IDs to put back in the inbox now (one or more)
    #[arg(required = true)]
    pub message_ids: Vec<String>,
}

pub async fn run(args: &SnoozeArgs) -> anyhow::Result<()> {
    let db = crate::context::open_db()?;
    if args.list {
        let value = writes::list_snoozes(&db)?;
        println!("{}", crate::service::render(&value)?);
        return Ok(());
    }

    let until = args
        .until
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("--until is required"))?;
    let until_ts = parse_until(until)?;
    debug!(count = args.message_ids.len(), until_ts, "snooze");

    let cfg = crate::context::config();
    let store_path = crate::context::store_path();
    let value = writes::snooze(&db, cfg, &store_path, &args.message_ids, until_ts).await?;
    println!("{}", crate::service::render(&value)?);
    Ok(())
}

pub async fn run_unsnooze(args: &UnsnoozeArgs) -> anyhow::Result<()> {
    debug!(count = args.message_ids.len(), "unsnooze");
    let cfg = crate::context::config();
    let db = crate::context::open_db()?;
    let store_path = crate::context::store_path();
    let value = writes::unsnooze(&db, cfg, &store_path, &args.message_ids).await?;
    println!("{}", crate::service::render(&value)?);
    Ok(())
}

/// Parse `--until` in the local time zone. The result is in the future.
pub fn parse_until(input: &str) -> anyhow::Result<i64> {
    parse_until_at(input, Local::now())
}

/// Rewrite `--until <value>` / `--until=<value>` to a Unix timestamp.
///
/// In remote store mode the command runs on the remote host, whose time zone
/// may differ from the user's: the client resolves the time before proxying.
pub fn resolve_until_arg(args: &[String], until_ts: i64) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--until" {
            out.push(arg.clone());
            if iter.next().is_some() {
                out.push(until_ts.to_string());
            }
        } else if arg.starts_with("--until=") {
            out.push(format!("--until={until_ts}"));
        } else {
            out.push(arg.clone());
        }
    }
    out
}

pub(crate) fn parse_until_at<Tz: TimeZone>(input: &str, now: DateTime<Tz>) -> anyhow::Result<i64> {
    let s = input.trim().to_lowercase();
    let ts = parse_until_inner(&s, &now).ok_or_else(|| {
        anyhow::anyhow!(
            "Cannot parse --until '{input}'. Use HH:MM, YYYY-MM-DD HH:MM, YYYY-MM-DD, a Unix timestamp, \
             tomorrow, a weekday (monday, next fri), or a duration (30m, 3h, 2d, 1w)."
        )
    })??;
    if ts <= now.timestamp() {
        anyhow::bail!("--until '{input}' is in the past");
    }
    Ok(ts)
}

/// `None` when the format is not recognised; `Some(Err)` when it is but the
/// value is invalid (a local time skipped by a DST change, …).
fn parse_until_inner<Tz: TimeZone>(s: &str, now: &DateTime<Tz>) -> Option<anyhow::Result<i64>> {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        return Some(s.parse::<i64>().map_err(Into::into));
    }

    if let Some(d) = parse_duration(s) {
        return Some(Ok(now.timestamp() + d.num_seconds()));
    }

    let today = now.naive_local().date();

    if let Ok(time) = NaiveTime::parse_from_str(s, "%H:%M") {
        // Always today: a time already past is rejected below, not moved to tomorrow.
        return Some(local_ts(now, today, time));
    }

    if let Ok(naive) = NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M") {
        return Some(local_ts(now, naive.date(), naive.time()));
    }

    if let Ok(date) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Some(local_ts(now, date, default_wake_time()));
    }

    // `tomorrow`, `monday`, `next monday`, optionally followed by `HH:MM`.
    let (day, time) = match s.rsplit_once(' ') {
        Some((day, t)) => match NaiveTime::parse_from_str(t, "%H:%M") {
            Ok(time) => (day.trim(), time),
            Err(_) => (s, default_wake_time()),
        },
        None => (s, default_wake_time()),
    };

    if day == "tomorrow" {
        return Some(local_ts(now, today.succ_opt()?, time));
    }

    let weekday = parse_weekday(day.strip_prefix("next ").unwrap_or(day).trim())?;
    // Always the next such day, never today: "monday" on a Monday is a week away.
    let mut days_ahead = (weekday.num_days_from_monday() as i64
        - today.weekday().num_days_from_monday() as i64)
        .rem_euclid(7);
    if days_ahead == 0 {
        days_ahead = 7;
    }
    Some(local_ts(now, today + Duration::days(days_ahead), time))
}

fn default_wake_time() -> NaiveTime {
    NaiveTime::from_hms_opt(DEFAULT_WAKE_HOUR, 0, 0).expect("valid wake hour")
}

fn local_ts<Tz: TimeZone>(
    now: &DateTime<Tz>,
    date: NaiveDate,
    time: NaiveTime,
) -> anyhow::Result<i64> {
    now.timezone()
        .from_local_datetime(&NaiveDateTime::new(date, time))
        .earliest()
        .map(|dt| dt.timestamp())
        .ok_or_else(|| anyhow::anyhow!("{date} {time} does not exist in the local time zone"))
}

fn parse_duration(s: &str) -> Option<Duration> {
    let unit = s.chars().last()?;
    let n: i64 = s[..s.len() - unit.len_utf8()].trim().parse().ok()?;
    if n <= 0 {
        return None;
    }
    match unit {
        'm' => Some(Duration::minutes(n)),
        'h' => Some(Duration::hours(n)),
        'd' => Some(Duration::days(n)),
        'w' => Some(Duration::weeks(n)),
        _ => None,
    }
}

fn parse_weekday(s: &str) -> Option<Weekday> {
    Some(match s {
        "monday" | "mon" => Weekday::Mon,
        "tuesday" | "tue" | "tues" => Weekday::Tue,
        "wednesday" | "wed" => Weekday::Wed,
        "thursday" | "thu" | "thurs" => Weekday::Thu,
        "friday" | "fri" => Weekday::Fri,
        "saturday" | "sat" => Weekday::Sat,
        "sunday" | "sun" => Weekday::Sun,
        _ => return None,
    })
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

    fn parse(s: &str) -> i64 {
        parse_until_at(s, now()).unwrap()
    }

    #[test]
    fn absolute_date_and_time() {
        assert_eq!(parse("2026-12-24 09:00"), at(2026, 12, 24, 9, 0));
    }

    #[test]
    fn date_alone_wakes_at_8() {
        assert_eq!(parse("2026-12-28"), at(2026, 12, 28, 8, 0));
    }

    #[test]
    fn time_later_today() {
        assert_eq!(parse("18:00"), at(2026, 12, 23, 18, 0));
    }

    #[test]
    fn time_already_past_today_is_rejected() {
        let err = parse_until_at("09:00", now()).unwrap_err();
        assert!(err.to_string().contains("in the past"), "{err}");
    }

    #[test]
    fn unix_timestamp() {
        let ts = at(2027, 1, 1, 0, 0);
        assert_eq!(parse(&ts.to_string()), ts);
    }

    #[test]
    fn tomorrow_defaults_to_8_and_accepts_a_time() {
        assert_eq!(parse("tomorrow"), at(2026, 12, 24, 8, 0));
        assert_eq!(parse("Tomorrow 14:15"), at(2026, 12, 24, 14, 15));
    }

    #[test]
    fn weekdays_are_always_ahead() {
        assert_eq!(parse("next monday"), at(2026, 12, 28, 8, 0));
        assert_eq!(parse("monday"), at(2026, 12, 28, 8, 0));
        assert_eq!(parse("fri 17:00"), at(2026, 12, 25, 17, 0));
        // Today is a Wednesday: "wednesday" is next week.
        assert_eq!(parse("wednesday"), at(2026, 12, 30, 8, 0));
    }

    #[test]
    fn relative_durations() {
        let base = now().timestamp();
        assert_eq!(parse("30m"), base + 30 * 60);
        assert_eq!(parse("3h"), base + 3 * 3600);
        assert_eq!(parse("2d"), base + 2 * 86400);
        assert_eq!(parse("1w"), base + 7 * 86400);
    }

    #[test]
    fn past_and_garbage_are_rejected() {
        assert!(parse_until_at("2020-01-01 09:00", now()).is_err());
        assert!(parse_until_at("0m", now()).is_err());
        assert!(parse_until_at("someday", now()).is_err());
        assert!(parse_until_at("", now()).is_err());
    }

    #[test]
    fn resolve_until_arg_rewrites_both_forms() {
        let args: Vec<String> = ["snooze", "m1", "--until", "tomorrow", "m2"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            resolve_until_arg(&args, 42),
            vec!["snooze", "m1", "--until", "42", "m2"]
        );
        let args = vec!["snooze".to_string(), "--until=3h".to_string()];
        assert_eq!(resolve_until_arg(&args, 7), vec!["snooze", "--until=7"]);
    }
}
