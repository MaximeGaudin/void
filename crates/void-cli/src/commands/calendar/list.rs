use super::args::ListArgs;
use crate::service::reads::{self, CalendarQuery};

/// `void calendar list` (and its former spellings).
pub(super) async fn run_list(args: &ListArgs) -> anyhow::Result<()> {
    let db = if args.refresh {
        let db = crate::context::open_db_writable()?;
        let cfg = crate::context::config();
        let store_path = crate::context::store_path();
        for warning in
            reads::refresh_calendars(cfg, &store_path, &db, args.connection.as_deref()).await
        {
            eprintln!("Warning: {warning}");
        }
        db
    } else {
        crate::context::open_db()?
    };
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
