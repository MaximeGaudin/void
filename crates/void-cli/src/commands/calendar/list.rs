use super::args::ListArgs;
use crate::service::reads::{self, CalendarQuery};

/// `void calendar list` (and its former spellings).
pub(super) fn run_list(args: &ListArgs) -> anyhow::Result<()> {
    let db = crate::context::open_db()?;
    let query = CalendarQuery {
        day: args.day.as_deref(),
        from: args.from.as_deref(),
        to: args.to.as_deref(),
        week: args.week,
        connection: args.connection.as_deref(),
        connector: None,
        size: args.size,
        page: args.page,
    };
    let value = reads::calendar_list(&db, &query)?;
    crate::output::emit_envelope(&value)
}
