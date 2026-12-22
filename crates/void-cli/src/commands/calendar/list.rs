use chrono::{Datelike, Local};

use super::args::ListArgs;
use crate::service::reads::{self, CalendarQuery};

/// `void calendar list` (and its former spellings).
pub(super) fn run_list(args: &ListArgs) -> anyhow::Result<()> {
    let db = crate::context::open_db()?;
    // `--week`: Monday to Sunday of the current week, as whole days.
    let (from, to) = if args.week {
        let (monday, sunday) = week_days(Local::now().date_naive());
        (Some(monday), Some(sunday))
    } else {
        (args.from.clone(), args.to.clone())
    };
    let query = CalendarQuery {
        day: args.day.as_deref(),
        from: from.as_deref(),
        to: to.as_deref(),
        connection: args.connection.as_deref(),
        connector: None,
    };
    let value = reads::calendar_list(&db, &query)?;
    crate::output::emit_envelope(&value)
}

/// Monday and Sunday (`YYYY-MM-DD`) of the week containing `today`.
fn week_days(today: chrono::NaiveDate) -> (String, String) {
    let monday = today - chrono::Duration::days(today.weekday().num_days_from_monday() as i64);
    let sunday = monday + chrono::Duration::days(6);
    (monday.to_string(), sunday.to_string())
}

#[cfg(test)]
mod tests {
    use super::week_days;

    #[test]
    fn week_runs_monday_to_sunday() {
        let wed = chrono::NaiveDate::from_ymd_opt(2026, 12, 23).unwrap();
        assert_eq!(week_days(wed), ("2026-12-21".into(), "2026-12-27".into()));
        let mon = chrono::NaiveDate::from_ymd_opt(2026, 12, 21).unwrap();
        assert_eq!(week_days(mon).0, "2026-12-21");
    }
}
