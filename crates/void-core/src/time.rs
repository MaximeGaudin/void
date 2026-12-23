//! One parser for every date/time a user types on the command line.
//!
//! `snooze --until`, `send --at`, `slack schedule --at`, `calendar --start`,
//! `calendar --day` and the `--since`/`--until` filters each had their own
//! parser, with different formats, default hours, DST rules and time zones.
//! [`parse_instant`] is the superset (built from the `snooze --until` parser,
//! the most complete one), and [`parse_local_date`] covers date-only filters.
//!
//! Both take `now` explicitly (in the user's time zone), so callers resolve
//! the input on the client, and tests use a fixed clock.
//!
//! Rules:
//! - Local times are interpreted in `now`'s time zone.
//! - A local time that occurs twice (DST overlap) resolves to the earliest.
//! - An explicit local time that does not exist (DST gap) is an error; a
//!   *default* time of day (date-only input, `tomorrow`, a weekday) that falls
//!   in a gap moves forward to the first instant that exists.
//! - Arithmetic is checked: huge durations or timestamps are errors, never
//!   panics.
//! - Past instants are accepted; whether the past is valid is the caller's call.

use chrono::{
    DateTime, Datelike, Duration, LocalResult, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc,
    Weekday,
};

/// A value that [`parse_instant`] or [`parse_local_date`] rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TimeParseError {
    /// The text matches no supported format.
    #[error(
        "cannot parse '{0}' as a date/time. Use HH:MM, YYYY-MM-DD, YYYY-MM-DD HH:MM, \
         YYYY-MM-DDTHH:MM[:SS], an RFC 3339 time, a Unix timestamp in seconds, \
         today/tomorrow, a weekday (monday, next fri) optionally followed by HH:MM, \
         or a duration (30m, 3h, 2d, 1w)"
    )]
    Unrecognized(String),
    /// The text matches no supported date format.
    #[error("cannot parse '{0}' as a date. Use YYYY-MM-DD, today, tomorrow or yesterday")]
    UnrecognizedDate(String),
    /// The local time is skipped by a daylight-saving change.
    #[error("{0} does not exist in the local time zone (skipped by a daylight-saving change)")]
    NonexistentLocalTime(NaiveDateTime),
    /// The value cannot be represented (overflow, year out of range).
    #[error("'{0}' is out of range")]
    OutOfRange(String),
    /// A 13 to 16 digit number: almost certainly milliseconds, not seconds.
    #[error("'{0}' looks like a timestamp in milliseconds; pass seconds (divide by 1000)")]
    LooksLikeMilliseconds(String),
}

/// Parse a point in time typed by a user.
///
/// Accepted (case-insensitive keywords, surrounding spaces ignored):
///
/// | Input | Meaning |
/// |---|---|
/// | `1767225600` | Unix timestamp, seconds |
/// | `30m`, `3h`, `2d`, `1w` | `now` plus the duration |
/// | `HH:MM`, `HH:MM:SS` | today at that local time |
/// | `YYYY-MM-DD` | that day at `default_time` |
/// | `YYYY-MM-DD HH:MM[:SS]`, `YYYY-MM-DDTHH:MM[:SS]` | local date and time |
/// | RFC 3339 (`2026-03-31T17:00:00+02:00`, `…Z`) | that exact instant |
/// | `today`, `tomorrow`, `yesterday` `[HH:MM]` | that day at the time, else `default_time` |
/// | `monday`, `mon`, `next fri` `[HH:MM]` | the next such day (never today), same time rule |
///
/// Local times use `now`'s time zone. See the module documentation for the
/// DST and overflow rules.
pub fn parse_instant<Tz: TimeZone>(
    input: &str,
    now: &DateTime<Tz>,
    default_time: NaiveTime,
) -> Result<DateTime<Utc>, TimeParseError> {
    let raw = input.trim();
    let s = raw.to_lowercase();
    let unrecognized = || TimeParseError::Unrecognized(input.to_string());
    if s.is_empty() {
        return Err(unrecognized());
    }
    let tz = now.timezone();

    if s.bytes().all(|b| b.is_ascii_digit()) {
        return parse_unix_seconds(&s);
    }

    if let Some(d) = parse_duration(&s)? {
        return now
            .with_timezone(&Utc)
            .checked_add_signed(d)
            .ok_or_else(|| TimeParseError::OutOfRange(input.to_string()));
    }

    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Ok(dt.with_timezone(&Utc));
    }

    for fmt in [
        "%Y-%m-%d %H:%M",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%dT%H:%M:%S",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(raw, fmt) {
            return resolve_local(&tz, naive);
        }
    }

    let today = now.naive_local().date();

    if let Some(time) = parse_time_of_day(&s) {
        return resolve_local(&tz, today.and_time(time));
    }

    if let Ok(date) = NaiveDate::parse_from_str(&s, "%Y-%m-%d") {
        return resolve_local_or_later(&tz, date.and_time(default_time));
    }

    // `<day>` or `<day> HH:MM`, where day is a keyword or a weekday.
    let (day, explicit_time) = match s.rsplit_once(' ') {
        Some((day, t)) => match parse_time_of_day(t) {
            Some(time) => (day.trim(), Some(time)),
            None => (s.as_str(), None),
        },
        None => (s.as_str(), None),
    };
    let date = day_keyword(day, today)
        .or_else(|| {
            let weekday = parse_weekday(day.strip_prefix("next ").unwrap_or(day).trim())?;
            Some(next_weekday(today, weekday))
        })
        .flatten()
        .ok_or_else(unrecognized)?;

    match explicit_time {
        Some(time) => resolve_local(&tz, date.and_time(time)),
        None => resolve_local_or_later(&tz, date.and_time(default_time)),
    }
}

/// Parse a calendar day typed by a user: `YYYY-MM-DD`, `today`, `tomorrow`
/// or `yesterday` (relative to `now`'s local date).
///
/// Turn the result into instants with [`start_of_local_day`]; a day range
/// `[from, to]` is `start_of_local_day(from) .. start_of_local_day(to + 1)`.
pub fn parse_local_date<Tz: TimeZone>(
    input: &str,
    now: &DateTime<Tz>,
) -> Result<NaiveDate, TimeParseError> {
    let s = input.trim().to_lowercase();
    let today = now.naive_local().date();
    if let Some(date) = day_keyword(&s, today) {
        return date.ok_or_else(|| TimeParseError::OutOfRange(input.to_string()));
    }
    NaiveDate::parse_from_str(&s, "%Y-%m-%d")
        .map_err(|_| TimeParseError::UnrecognizedDate(input.to_string()))
}

/// First instant of `date` in `tz`, as UTC.
///
/// Usually local midnight; in a zone whose DST change happens at midnight
/// (the day starts at 01:00) it is the first local time that exists.
pub fn start_of_local_day<Tz: TimeZone>(
    tz: &Tz,
    date: NaiveDate,
) -> Result<DateTime<Utc>, TimeParseError> {
    resolve_local_or_later(tz, date.and_time(NaiveTime::MIN))
}

/// Resolve a local date-time in `tz`: the earliest instant when it occurs
/// twice, an error when it does not exist.
pub fn resolve_local<Tz: TimeZone>(
    tz: &Tz,
    naive: NaiveDateTime,
) -> Result<DateTime<Utc>, TimeParseError> {
    match tz.from_local_datetime(&naive) {
        LocalResult::Single(dt) | LocalResult::Ambiguous(dt, _) => Ok(dt.with_timezone(&Utc)),
        LocalResult::None => Err(TimeParseError::NonexistentLocalTime(naive)),
    }
}

/// Like [`resolve_local`], but a time skipped by a DST change moves forward
/// to the first local time that exists.
fn resolve_local_or_later<Tz: TimeZone>(
    tz: &Tz,
    naive: NaiveDateTime,
) -> Result<DateTime<Utc>, TimeParseError> {
    // DST gaps are at most a few hours; scan minute by minute up to a day.
    for minutes in 0..=24 * 60 {
        let Some(candidate) = naive.checked_add_signed(Duration::minutes(minutes)) else {
            break;
        };
        if let Ok(dt) = resolve_local(tz, candidate) {
            return Ok(dt);
        }
    }
    Err(TimeParseError::NonexistentLocalTime(naive))
}

fn parse_unix_seconds(digits: &str) -> Result<DateTime<Utc>, TimeParseError> {
    let out_of_range = || TimeParseError::OutOfRange(digits.to_string());
    let n: i64 = digits.parse().map_err(|_| out_of_range())?;
    if (1_000_000_000_000..10_000_000_000_000_000).contains(&n) {
        return Err(TimeParseError::LooksLikeMilliseconds(digits.to_string()));
    }
    DateTime::from_timestamp(n, 0).ok_or_else(out_of_range)
}

/// `30m`, `3h`, `2d`, `1w`. `Ok(None)` when the text is not a duration,
/// `Err` when it is one but does not fit.
fn parse_duration(s: &str) -> Result<Option<Duration>, TimeParseError> {
    let Some(unit) = s.chars().last() else {
        return Ok(None);
    };
    let number = s[..s.len() - unit.len_utf8()].trim();
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(None);
    }
    let out_of_range = || TimeParseError::OutOfRange(s.to_string());
    let n: i64 = number.parse().map_err(|_| out_of_range())?;
    if n == 0 {
        return Ok(None);
    }
    let d = match unit {
        'm' => Duration::try_minutes(n),
        'h' => Duration::try_hours(n),
        'd' => Duration::try_days(n),
        'w' => Duration::try_weeks(n),
        _ => return Ok(None),
    };
    d.map(Some).ok_or_else(out_of_range)
}

fn parse_time_of_day(s: &str) -> Option<NaiveTime> {
    NaiveTime::parse_from_str(s, "%H:%M")
        .or_else(|_| NaiveTime::parse_from_str(s, "%H:%M:%S"))
        .ok()
}

/// `Some(Some(date))` for a known keyword, `Some(None)` for a keyword whose
/// date overflows, `None` for anything else.
fn day_keyword(s: &str, today: NaiveDate) -> Option<Option<NaiveDate>> {
    match s {
        "today" => Some(Some(today)),
        "tomorrow" => Some(today.succ_opt()),
        "yesterday" => Some(today.pred_opt()),
        _ => None,
    }
}

/// The next `weekday` strictly after `today` (a week away when it is today).
fn next_weekday(today: NaiveDate, weekday: Weekday) -> Option<NaiveDate> {
    let mut days_ahead = (weekday.num_days_from_monday() as i64
        - today.weekday().num_days_from_monday() as i64)
        .rem_euclid(7);
    if days_ahead == 0 {
        days_ahead = 7;
    }
    today.checked_add_signed(Duration::days(days_ahead))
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
    use chrono::{FixedOffset, MappedLocalTime, Offset};

    /// A test zone with one DST period `[START, END)` (UTC timestamps).
    #[derive(Debug, Clone, Copy)]
    struct Toy<const STD: i32, const DST: i32, const START: i64, const END: i64>;

    impl<const STD: i32, const DST: i32, const START: i64, const END: i64> Toy<STD, DST, START, END> {
        fn offset_at(ts: i64) -> FixedOffset {
            let secs = if (START..END).contains(&ts) { DST } else { STD };
            FixedOffset::east_opt(secs).unwrap()
        }
    }

    impl<const STD: i32, const DST: i32, const START: i64, const END: i64> TimeZone
        for Toy<STD, DST, START, END>
    {
        type Offset = FixedOffset;

        fn from_offset(_: &FixedOffset) -> Self {
            Toy
        }

        fn offset_from_local_date(&self, local: &NaiveDate) -> MappedLocalTime<FixedOffset> {
            self.offset_from_local_datetime(&local.and_time(NaiveTime::MIN))
        }

        fn offset_from_local_datetime(
            &self,
            local: &NaiveDateTime,
        ) -> MappedLocalTime<FixedOffset> {
            // DST first: the larger offset gives the earlier instant.
            let found: Vec<FixedOffset> = [DST, STD]
                .into_iter()
                .filter(|off| {
                    let utc = local.and_utc().timestamp() - *off as i64;
                    Self::offset_at(utc).local_minus_utc() == *off
                })
                .map(|off| FixedOffset::east_opt(off).unwrap())
                .collect();
            match found.as_slice() {
                [] => MappedLocalTime::None,
                [one] => MappedLocalTime::Single(*one),
                [a, b, ..] => MappedLocalTime::Ambiguous(*a, *b),
            }
        }

        fn offset_from_utc_date(&self, utc: &NaiveDate) -> FixedOffset {
            self.offset_from_utc_datetime(&utc.and_time(NaiveTime::MIN))
        }

        fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> FixedOffset {
            Self::offset_at(utc.and_utc().timestamp()).fix()
        }
    }

    /// Paris-like: UTC+1, UTC+2 from 2026-03-29 01:00Z to 2026-10-25 01:00Z.
    type Paris = Toy<3600, 7200, 1_774_746_000, 1_792_890_000>;
    /// Cairo-like: UTC+2, UTC+3 from local midnight 2026-04-24 (gap 00:00-01:00).
    type Cairo = Toy<7200, 10800, 1_776_981_600, 1_793_307_600>;
    const PARIS: Paris = Toy;
    const CAIRO: Cairo = Toy;

    fn eight() -> NaiveTime {
        NaiveTime::from_hms_opt(8, 0, 0).unwrap()
    }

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
        parse_instant(s, &now(), eight()).unwrap().timestamp()
    }

    #[test]
    fn absolute_date_and_time_forms() {
        assert_eq!(parse("2026-12-24 09:00"), at(2026, 12, 24, 9, 0));
        assert_eq!(parse("2026-12-24T09:00"), at(2026, 12, 24, 9, 0));
        assert_eq!(parse("2026-12-24T09:00:00"), at(2026, 12, 24, 9, 0));
        assert_eq!(parse("2026-12-24 09:00:00"), at(2026, 12, 24, 9, 0));
        assert_eq!(parse("2026-12-24T08:00:00Z"), at(2026, 12, 24, 9, 0));
        assert_eq!(parse("2026-12-24T10:00:00+02:00"), at(2026, 12, 24, 9, 0));
    }

    #[test]
    fn date_alone_uses_the_default_time() {
        assert_eq!(parse("2026-12-28"), at(2026, 12, 28, 8, 0));
        let nine = NaiveTime::from_hms_opt(9, 0, 0).unwrap();
        assert_eq!(
            parse_instant("2026-12-28", &now(), nine)
                .unwrap()
                .timestamp(),
            at(2026, 12, 28, 9, 0)
        );
    }

    #[test]
    fn time_of_day_is_today_even_if_past() {
        assert_eq!(parse("18:00"), at(2026, 12, 23, 18, 0));
        assert_eq!(parse("18:00:30"), at(2026, 12, 23, 18, 0) + 30);
        // Past times are returned; the caller decides whether that is an error.
        assert_eq!(parse("09:00"), at(2026, 12, 23, 9, 0));
    }

    #[test]
    fn unix_timestamp_in_seconds() {
        let ts = at(2027, 1, 1, 0, 0);
        assert_eq!(parse(&ts.to_string()), ts);
    }

    #[test]
    fn milliseconds_and_huge_numbers_are_rejected_without_panic() {
        assert!(matches!(
            parse_instant("1798000000000", &now(), eight()),
            Err(TimeParseError::LooksLikeMilliseconds(_))
        ));
        assert!(matches!(
            parse_instant("9223372036854775807", &now(), eight()),
            Err(TimeParseError::OutOfRange(_))
        ));
        assert!(matches!(
            parse_instant("99999999999999999999999", &now(), eight()),
            Err(TimeParseError::OutOfRange(_))
        ));
    }

    #[test]
    fn huge_durations_are_rejected_without_panic() {
        for s in [
            "99999999999999999d",
            "99999999999999999w",
            "9999999999999999m",
        ] {
            assert!(
                matches!(
                    parse_instant(s, &now(), eight()),
                    Err(TimeParseError::OutOfRange(_))
                ),
                "{s}"
            );
        }
    }

    #[test]
    fn keywords_default_to_the_default_time_and_accept_a_time() {
        assert_eq!(parse("tomorrow"), at(2026, 12, 24, 8, 0));
        assert_eq!(parse("Tomorrow 14:15"), at(2026, 12, 24, 14, 15));
        assert_eq!(parse("today 18:00"), at(2026, 12, 23, 18, 0));
        assert_eq!(parse("yesterday"), at(2026, 12, 22, 8, 0));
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
    fn garbage_is_rejected() {
        for s in [
            "",
            "   ",
            "0m",
            "someday",
            "25:00",
            "2026-13-01",
            "-5m",
            "3x",
        ] {
            assert!(parse_instant(s, &now(), eight()).is_err(), "{s:?}");
        }
    }

    #[test]
    fn dst_overlap_resolves_to_the_earliest_instant() {
        // 2026-10-25 02:30 happens twice in Paris: first at UTC+2.
        let now = PARIS.with_ymd_and_hms(2026, 10, 20, 12, 0, 0).unwrap();
        let got = parse_instant("2026-10-25 02:30", &now, eight()).unwrap();
        assert_eq!(got.to_rfc3339(), "2026-10-25T00:30:00+00:00");
    }

    #[test]
    fn explicit_time_in_a_dst_gap_is_an_error() {
        // 2026-03-29 02:30 does not exist in Paris.
        let now = PARIS.with_ymd_and_hms(2026, 3, 20, 12, 0, 0).unwrap();
        let err = parse_instant("2026-03-29 02:30", &now, eight()).unwrap_err();
        assert!(matches!(err, TimeParseError::NonexistentLocalTime(_)));
        assert!(err.to_string().contains("does not exist"), "{err}");
    }

    #[test]
    fn default_time_in_a_dst_gap_moves_forward() {
        // Cairo-like: 2026-04-24 00:00 does not exist; the day starts at 01:00.
        let now = CAIRO.with_ymd_and_hms(2026, 4, 20, 12, 0, 0).unwrap();
        let got = parse_instant("2026-04-24", &now, NaiveTime::MIN).unwrap();
        assert_eq!(got.to_rfc3339(), "2026-04-23T22:00:00+00:00");
        let start =
            start_of_local_day(&CAIRO, NaiveDate::from_ymd_opt(2026, 4, 24).unwrap()).unwrap();
        assert_eq!(start, got);
    }

    #[test]
    fn local_date_keywords_and_iso() {
        let d = |y, m, dd| NaiveDate::from_ymd_opt(y, m, dd).unwrap();
        assert_eq!(parse_local_date("today", &now()).unwrap(), d(2026, 12, 23));
        assert_eq!(
            parse_local_date("Tomorrow", &now()).unwrap(),
            d(2026, 12, 24)
        );
        assert_eq!(
            parse_local_date("yesterday", &now()).unwrap(),
            d(2026, 12, 22)
        );
        assert_eq!(
            parse_local_date(" 2026-02-28 ", &now()).unwrap(),
            d(2026, 2, 28)
        );
        assert!(matches!(
            parse_local_date("2026-02-30", &now()),
            Err(TimeParseError::UnrecognizedDate(_))
        ));
    }

    #[test]
    fn start_of_local_day_is_local_midnight() {
        let start =
            start_of_local_day(&PARIS, NaiveDate::from_ymd_opt(2026, 7, 1).unwrap()).unwrap();
        assert_eq!(start.to_rfc3339(), "2026-06-30T22:00:00+00:00");
    }
}
