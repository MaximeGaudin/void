use clap::{Args, Subcommand};

/// Google Calendar `visibility` values.
const VISIBILITY_VALUES: [&str; 4] = ["default", "public", "private", "confidential"];
/// Google Calendar `transparency` values.
const TRANSPARENCY_VALUES: [&str; 2] = ["opaque", "transparent"];

/// `void calendar <subcommand>`; without one, `void calendar` lists today's
/// events. The list flags given directly to `void calendar` (`--day`,
/// `--from`, `--to`, `--connection`) are the former spelling of
/// `void calendar list`, kept hidden.
#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct CalendarArgs {
    #[command(subcommand)]
    pub command: Option<CalendarCommand>,
    #[command(flatten)]
    pub legacy: LegacyListArgs,
}

#[derive(Debug, Subcommand)]
pub enum CalendarCommand {
    /// List events from the synced calendar (default: today)
    List(ListArgs),
    /// This week's events (hidden: `void calendar list --week`)
    #[command(hide = true)]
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

/// Events per page of `calendar list` unless `-n` says otherwise.
pub const DEFAULT_LIST_LIMIT: i64 = 200;

/// `void calendar list` parameters, also the MCP `calendar` tool's (one
/// definition, so CLI and MCP defaults cannot drift). Every field has a
/// default.
#[derive(Debug, Clone, PartialEq, Eq, Args, serde::Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ListArgs {
    /// Events of one day (YYYY-MM-DD, today, tomorrow, yesterday)
    #[arg(long, short, value_parser = crate::commands::time_args::day_arg, conflicts_with_all = ["from", "to", "week"])]
    pub day: Option<String>,
    /// From this day (included)
    #[arg(long, value_parser = crate::commands::time_args::bound_arg)]
    pub from: Option<String>,
    /// To this day (included)
    #[arg(long, value_parser = crate::commands::time_args::bound_arg)]
    pub to: Option<String>,
    /// This week, Monday to Sunday (instead of the day/range filter)
    #[arg(long, conflicts_with_all = ["from", "to"])]
    pub week: bool,
    /// Filter by calendar connection
    #[arg(long)]
    pub connection: Option<String>,
    /// Filter by connector (only `calendar` has events)
    #[arg(long, hide = true, value_parser = crate::output::connector_arg)]
    pub connector: Option<String>,
    /// Maximum number of events to return (`pagination.has_more` says when
    /// more are left)
    #[arg(
        short = 'n',
        long = "limit",
        default_value_t = DEFAULT_LIST_LIMIT,
        value_parser = crate::commands::pagination::limit_arg
    )]
    #[serde(alias = "limit")]
    pub size: i64,
    /// Page number (1-based)
    #[arg(long, default_value = "1", value_parser = crate::commands::pagination::page_arg)]
    pub page: i64,
    /// Ask Google Calendar for changes first (one request per calendar)
    /// instead of reading only what the last background sync stored
    #[arg(long)]
    pub refresh: bool,
}

impl Default for ListArgs {
    fn default() -> Self {
        Self {
            day: None,
            from: None,
            to: None,
            week: false,
            connection: None,
            connector: None,
            size: DEFAULT_LIST_LIMIT,
            page: 1,
            refresh: false,
        }
    }
}

#[derive(Debug, Args)]
pub struct LegacyListArgs {
    #[arg(long, short, hide = true, value_parser = crate::commands::time_args::day_arg)]
    pub day: Option<String>,
    #[arg(long, hide = true, value_parser = crate::commands::time_args::bound_arg)]
    pub from: Option<String>,
    #[arg(long, hide = true, value_parser = crate::commands::time_args::bound_arg)]
    pub to: Option<String>,
    #[arg(long, hide = true)]
    pub connection: Option<String>,
    /// Ignored: every calendar event comes from the calendar connector
    #[arg(long, hide = true, value_parser = crate::output::connector_arg)]
    pub connector: Option<String>,
}

impl CalendarArgs {
    /// The list request, whatever its spelling; `None` for other subcommands.
    pub fn list_args(&self) -> Option<ListArgs> {
        match &self.command {
            Some(CalendarCommand::List(a)) => Some(a.clone()),
            Some(CalendarCommand::Week) => Some(ListArgs {
                week: true,
                ..Default::default()
            }),
            None => Some(ListArgs {
                day: self.legacy.day.clone(),
                from: self.legacy.from.clone(),
                to: self.legacy.to.clone(),
                week: false,
                connection: self.legacy.connection.clone(),
                ..Default::default()
            }),
            Some(_) => None,
        }
    }
}

/// `calendar respond --status` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ResponseStatus {
    Accepted,
    Declined,
    Tentative,
}

impl ResponseStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Declined => "declined",
            Self::Tentative => "tentative",
        }
    }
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
    /// Your response
    #[arg(long, value_enum)]
    pub status: ResponseStatus,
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
