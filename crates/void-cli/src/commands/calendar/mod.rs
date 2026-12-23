//! Google Calendar CLI: list events, create/update/delete, availability.

mod api;
mod args;
pub(crate) mod list;
pub(crate) mod parsing;

pub use args::{CalendarArgs, CalendarCommand, ListArgs};

use tracing::debug;

/// Dispatch `void calendar` subcommands.
pub async fn run(args: &CalendarArgs) -> anyhow::Result<()> {
    if let Some(list) = args.list_args() {
        debug!(?list, "calendar list");
        return list::run_list(&list).await;
    }
    match &args.command {
        Some(CalendarCommand::Create(create_args)) => api::run_create(create_args).await,
        Some(CalendarCommand::Search(search_args)) => api::run_search(search_args).await,
        Some(CalendarCommand::Calendars) => api::run_calendars().await,
        Some(CalendarCommand::Update(update_args)) => api::run_update(update_args).await,
        Some(CalendarCommand::Respond(respond_args)) => api::run_respond(respond_args).await,
        Some(CalendarCommand::Delete(delete_args)) => api::run_delete(delete_args).await,
        Some(CalendarCommand::Availability(avail_args)) => api::run_availability(avail_args).await,
        Some(CalendarCommand::List(_) | CalendarCommand::Week) | None => {
            unreachable!("handled by list_args")
        }
    }
}
