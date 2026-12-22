//! `void snooze` / `void unsnooze`: hide inbox items until a given time.

use clap::Args;
use tracing::debug;

use crate::service::writes;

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
    super::time_args::future_instant(input, super::time_args::SNOOZE_DEFAULT_TIME, "--until")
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::time_args::{future_instant_at, SNOOZE_DEFAULT_TIME};
    use chrono::{DateTime, FixedOffset, TimeZone};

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

    fn parse_until_at(s: &str) -> anyhow::Result<i64> {
        future_instant_at(s, &now(), SNOOZE_DEFAULT_TIME, "--until")
    }

    #[test]
    fn date_alone_wakes_at_8() {
        assert_eq!(parse_until_at("2026-12-28").unwrap(), at(2026, 12, 28, 8, 0));
        assert_eq!(parse_until_at("tomorrow").unwrap(), at(2026, 12, 24, 8, 0));
    }

    #[test]
    fn time_already_past_today_is_rejected() {
        let err = parse_until_at("09:00").unwrap_err();
        assert!(err.to_string().contains("in the past"), "{err}");
    }

    #[test]
    fn overflowing_or_millisecond_values_are_rejected_without_panic() {
        assert!(parse_until_at("99999999999999999d").is_err());
        assert!(parse_until_at("9223372036854775807").is_err());
        assert!(parse_until_at("1798000000000").is_err());
    }

    #[test]
    fn past_and_garbage_are_rejected() {
        assert!(parse_until_at("2020-01-01 09:00").is_err());
        assert!(parse_until_at("0m").is_err());
        assert!(parse_until_at("someday").is_err());
        assert!(parse_until_at("").is_err());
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
