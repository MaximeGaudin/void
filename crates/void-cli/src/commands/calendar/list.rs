use super::args::ListArgs;
use crate::service::reads::{self, CalendarQuery};

impl ListArgs {
    pub fn query(&self) -> CalendarQuery<'_> {
        CalendarQuery {
            day: self.day.as_deref(),
            from: self.from.as_deref(),
            to: self.to.as_deref(),
            week: self.week,
            connection: self.connection.as_deref(),
            connector: self.connector.as_deref(),
            size: self.size,
            page: self.page,
        }
    }
}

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
    let value = reads::calendar_list(&db, &args.query())?;
    crate::output::emit_envelope(&value)
}
