//! Cron evaluation for `schedule` hooks.
//!
//! Cron fields are matched against the machine's **local** wall clock, the
//! same clock an active window without `utc_offset_hours` uses: a hook with
//! `0 8 * * mon-fri` runs at 08:00 local time on weekdays, across daylight
//! saving changes. In remote store mode "local" is the remote host's time
//! zone.

use chrono::{DateTime, Local, TimeZone, Utc};

/// Next time `cron` fires strictly after `after`, in local time.
pub fn next_cron_fire(cron: &croner::Cron, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
    next_cron_fire_in(cron, after, &Local)
}

/// Next time `cron` fires strictly after `after`, with cron fields matched
/// against the wall clock of `tz`.
pub fn next_cron_fire_in<Tz: TimeZone>(
    cron: &croner::Cron,
    after: DateTime<Utc>,
    tz: &Tz,
) -> Option<DateTime<Utc>> {
    cron.find_next_occurrence(&after.with_timezone(tz), false)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use chrono::FixedOffset;

    use super::*;

    fn cron(expr: &str) -> croner::Cron {
        croner::Cron::from_str(expr).unwrap()
    }

    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn cron_fields_use_the_given_zone() {
        let paris_winter = FixedOffset::east_opt(3600).unwrap();
        let next = next_cron_fire_in(
            &cron("0 8 * * *"),
            utc("2026-12-22T00:00:00Z"),
            &paris_winter,
        );
        assert_eq!(next, Some(utc("2026-12-22T07:00:00Z")));

        let sf = FixedOffset::west_opt(8 * 3600).unwrap();
        let next = next_cron_fire_in(&cron("0 8 * * *"), utc("2026-12-22T00:00:00Z"), &sf);
        assert_eq!(next, Some(utc("2026-12-22T16:00:00Z")));
    }

    #[test]
    fn weekday_field_uses_the_local_day() {
        // Friday 23:30 in UTC-8 is Saturday 07:30 UTC: a Mon-Fri 23:45 slot
        // still belongs to Friday local time.
        let sf = FixedOffset::west_opt(8 * 3600).unwrap();
        let next = next_cron_fire_in(
            &cron("45 23 * * mon-fri"),
            utc("2026-12-26T07:30:00Z"), // Sat 26 Dec 07:30 UTC = Fri 23:30 local
            &sf,
        );
        assert_eq!(next, Some(utc("2026-12-26T07:45:00Z")));
    }

    #[test]
    fn local_matches_the_system_zone() {
        let after = Utc::now();
        assert_eq!(
            next_cron_fire(&cron("0 8 * * *"), after),
            next_cron_fire_in(&cron("0 8 * * *"), after, &Local)
        );
    }
}
