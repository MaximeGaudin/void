use clap::{Args, Subcommand};

use crate::output::CONNECTOR_FILTER_HELP;

/// Google Calendar `visibility` values.
const VISIBILITY_VALUES: [&str; 4] = ["default", "public", "private", "confidential"];
/// Google Calendar `transparency` values.
const TRANSPARENCY_VALUES: [&str; 2] = ["opaque", "transparent"];

#[derive(Debug, Args)]
pub struct CalendarArgs {
    #[command(subcommand)]
    pub command: Option<CalendarCommand>,
    /// Show events for a specific day (YYYY-MM-DD, "today", "tomorrow", "yesterday")
    #[arg(long, short, value_parser = crate::commands::time_args::day_arg)]
    pub day: Option<String>,
    /// Start date filter (YYYY-MM-DD)
    #[arg(long, value_parser = crate::commands::time_args::bound_arg)]
    pub from: Option<String>,
    /// End date filter (YYYY-MM-DD)
    #[arg(long, value_parser = crate::commands::time_args::bound_arg)]
    pub to: Option<String>,
    /// Filter by calendar connection
    #[arg(long)]
    pub connection: Option<String>,
    #[arg(long, help = CONNECTOR_FILTER_HELP, value_parser = crate::output::connector_arg)]
    pub connector: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum CalendarCommand {
    /// Show this week's events
    Week,
    /// Create a new calendar event
    Create(CreateEventArgs),
    /// Search events by keyword (queries Google Calendar API directly)
    Search(SearchEventArgs),
    /// List available calendars
    Calendars,
    /// Update an existing event
    Update(UpdateEventArgs),
    /// Respond to an event invitation (accept/decline/tentative)
    Respond(RespondEventArgs),
    /// Delete an event
    Delete(DeleteEventArgs),
    /// Check attendees' availability (free/busy)
    Availability(AvailabilityArgs),
}

#[derive(Debug, Args)]
pub struct CreateEventArgs {
    /// Event title
    #[arg(long)]
    pub title: String,
    /// Event description / notes
    #[arg(long)]
    pub description: Option<String>,
    /// Start time, local (e.g. 2026-03-31T17:00, "tomorrow 14:00")
    #[arg(long, value_parser = crate::commands::time_args::instant_arg)]
    pub start: String,
    /// End time, local (default: start + 30min)
    #[arg(long, value_parser = crate::commands::time_args::instant_arg)]
    pub end: Option<String>,
    /// Auto-attach Google Meet link
    #[arg(long)]
    pub meet: bool,
    /// Attendee emails (repeat or comma-separate)
    #[arg(long, value_delimiter = ',')]
    pub attendees: Vec<String>,
    /// Event visibility (omit to use the calendar default)
    #[arg(long, value_parser = VISIBILITY_VALUES)]
    pub visibility: Option<String>,
    /// Busy/free status: opaque (busy) or transparent (free). Omit for busy
    #[arg(long, value_parser = TRANSPARENCY_VALUES)]
    pub transparency: Option<String>,
    /// Calendar connection to use
    #[arg(long)]
    pub connection: Option<String>,
}

#[derive(Debug, Args)]
pub struct SearchEventArgs {
    /// Search query
    pub query: String,
    /// Start date filter (YYYY-MM-DD)
    #[arg(long, value_parser = crate::commands::time_args::bound_arg)]
    pub from: Option<String>,
    /// End date filter, inclusive (YYYY-MM-DD)
    #[arg(long, value_parser = crate::commands::time_args::bound_arg)]
    pub to: Option<String>,
    /// Calendar connection to use
    #[arg(long)]
    pub connection: Option<String>,
}

#[derive(Debug, Args)]
pub struct UpdateEventArgs {
    /// Event ID to update (use `void calendar` to find IDs)
    pub event_id: String,
    /// New title
    #[arg(long)]
    pub title: Option<String>,
    /// New description
    #[arg(long)]
    pub description: Option<String>,
    /// New start time, local (e.g. 2026-03-31T17:00)
    #[arg(long, value_parser = crate::commands::time_args::instant_arg)]
    pub start: Option<String>,
    /// New end time, local (e.g. 2026-03-31T17:30)
    #[arg(long, value_parser = crate::commands::time_args::instant_arg)]
    pub end: Option<String>,
    /// New event visibility
    #[arg(long, value_parser = VISIBILITY_VALUES)]
    pub visibility: Option<String>,
    /// New busy/free status: opaque (busy) or transparent (free)
    #[arg(long, value_parser = TRANSPARENCY_VALUES)]
    pub transparency: Option<String>,
    /// Calendar connection to use
    #[arg(long)]
    pub connection: Option<String>,
}

#[derive(Debug, Args)]
pub struct RespondEventArgs {
    /// Event ID to respond to
    pub event_id: String,
    /// Response: accepted, declined, tentative
    #[arg(long)]
    pub status: String,
    /// Optional note/comment with your response
    #[arg(long)]
    pub comment: Option<String>,
    /// Your attendee email (defaults to the account's own entry on the guest list)
    #[arg(long)]
    pub email: Option<String>,
    /// Calendar connection to use
    #[arg(long)]
    pub connection: Option<String>,
}

#[derive(Debug, Args)]
pub struct AvailabilityArgs {
    /// Email addresses to check (repeat or comma-separate)
    #[arg(long, required = true, value_delimiter = ',')]
    pub attendees: Vec<String>,
    /// Start of time window (local date or time, or RFC 3339)
    #[arg(long, value_parser = crate::commands::time_args::instant_arg)]
    pub from: String,
    /// End of time window (local date or time, or RFC 3339)
    #[arg(long, value_parser = crate::commands::time_args::instant_arg)]
    pub to: String,
    /// Calendar connection to use
    #[arg(long)]
    pub connection: Option<String>,
}

#[derive(Debug, Args)]
pub struct DeleteEventArgs {
    /// Event ID to delete
    pub event_id: String,
    /// Calendar connection to use
    #[arg(long)]
    pub connection: Option<String>,
}
