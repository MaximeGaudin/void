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

/// `args`, a `calendar list --refresh` for the server of a remote store, with
/// the days asked for as two instants. A day, "today" by default, is one of
/// this machine, whose time zone the server may not share.
pub(crate) fn with_client_window(
    args: Vec<String>,
    list: &ListArgs,
) -> anyhow::Result<Vec<String>> {
    let (start, end) = reads::calendar_window(&list.query())?;
    let mut out = Vec::with_capacity(args.len() + 4);
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let flag = arg.split_once('=').map_or(arg.as_str(), |(flag, _)| flag);
        match flag {
            "--week" => {}
            "--day" | "--from" | "--to" | "-d" => {
                if flag == arg {
                    args.next();
                }
            }
            // `-dtoday`
            _ if arg.starts_with("-d") => {}
            _ => out.push(arg),
        }
    }
    out.extend(["--from".into(), start.to_string()]);
    out.extend(["--to".into(), end.to_string()]);
    Ok(out)
}
