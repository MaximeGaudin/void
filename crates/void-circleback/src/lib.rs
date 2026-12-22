//! Circleback connector: meeting notes, action items and transcripts.
//!
//! Read-only. Each meeting becomes a conversation; its AI notes, action items
//! and transcript turns become messages sharing one context group, so the
//! inbox shows a single row per meeting while `void messages` and `void search`
//! reach every spoken turn.

pub mod api;
pub mod connector;

pub const CONNECTOR_ID: &str = "circleback";

/// How far back the first sync reaches when the user keeps the default.
pub const DEFAULT_BACKFILL_DAYS: u32 = 365;

/// Days the first sync really fetches: `backfill_days`, but never more than
/// `retention_days` (when retention is on, `0` = keep everything). Anything
/// older would be deleted by the retention job within a day of the download.
pub fn effective_backfill_days(backfill_days: u32, retention_days: u64) -> u32 {
    if retention_days == 0 {
        backfill_days
    } else {
        backfill_days.min(u32::try_from(retention_days).unwrap_or(u32::MAX))
    }
}

#[cfg(test)]
mod backfill_tests {
    use super::effective_backfill_days;

    #[test]
    fn backfill_is_clamped_to_retention() {
        assert_eq!(effective_backfill_days(365, 15), 15);
        assert_eq!(effective_backfill_days(7, 15), 7);
        assert_eq!(effective_backfill_days(365, 0), 365, "retention off");
    }
}
