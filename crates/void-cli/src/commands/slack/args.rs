use clap::{Args, Subcommand};

#[derive(Debug, Args)]
pub struct SlackArgs {
    #[command(subcommand)]
    pub command: SlackCommand,
}

#[derive(Debug, Subcommand)]
pub enum SlackCommand {
    /// Add an emoji reaction to a message
    React(ReactArgs),
    /// Edit an existing message
    Edit(EditArgs),
    /// Schedule a message to be sent later
    Schedule(ScheduleArgs),
    /// Open (or get) a direct message or group conversation with one or more users
    Open(OpenArgs),
    /// Forward a message (hidden alias of `void forward`)
    #[command(hide = true)]
    Forward(ForwardArgs),
    /// Show messages saved for later (Slack Later view)
    Saved(super::saved::SavedArgs),
    /// List the workspace's own emoji: name, image, alias
    Emoji(super::emoji::EmojiArgs),
    /// Download file attachment(s) (hidden alias of `void download`)
    #[command(hide = true)]
    Download(DownloadArgs),
}

#[derive(Debug, Args)]
pub struct ReactArgs {
    /// Message ID (void internal ID)
    pub message_id: String,
    /// Emoji name (without colons, e.g. "thumbsup", "eyes", "white_check_mark")
    #[arg(long)]
    pub emoji: String,
    /// Slack connection id (defaults to the message's connection)
    #[arg(long)]
    pub connection: Option<String>,
}

/// `void slack edit` parameters, also the MCP `edit` tool's.
#[derive(Debug, Clone, Args, serde::Deserialize, schemars::JsonSchema)]
pub struct EditArgs {
    /// Void message ID (`{connection}-{channel}-{ts}`) or Slack permalink
    pub message_id: String,
    /// Replacement message text
    #[arg(long)]
    pub message: String,
    /// Slack connection id (defaults to the message's connection)
    #[arg(long)]
    pub connection: Option<String>,
}

impl EditArgs {
    /// Edit the message: the one call behind `void slack edit` and the MCP
    /// `edit` tool. Returns the edited message's Slack `ts`.
    pub async fn execute(
        &self,
        db: &void_core::db::Database,
        cfg: &void_core::config::VoidConfig,
    ) -> anyhow::Result<String> {
        crate::service::writes::edit(
            db,
            cfg,
            crate::service::writes::EditParams {
                message_id: &self.message_id,
                message: &self.message,
                connection: self.connection.as_deref(),
            },
        )
        .await
    }
}

#[derive(Debug, Args)]
pub struct ScheduleArgs {
    /// Channel name or ID to send to
    #[arg(long = "to", alias = "channel")]
    pub channel: String,
    /// Message text
    #[arg(long)]
    pub message: String,
    /// When to send, local time ("14:00", "tomorrow 9:00", "2026-12-24 09:00")
    #[arg(long, value_parser = crate::commands::time_args::instant_arg)]
    pub at: String,
    /// Thread timestamp to reply in a thread
    #[arg(long)]
    pub thread: Option<String>,
    /// Slack connection to use
    #[arg(long)]
    pub connection: Option<String>,
}

#[derive(Debug, Args)]
pub struct ForwardArgs {
    /// Message ID (void internal ID)
    pub message_id: String,
    /// Channel or user ID to forward to
    #[arg(long)]
    pub to: String,
    /// Optional comment to include above the forwarded message
    #[arg(long)]
    pub comment: Option<String>,
    /// Slack connection to use
    #[arg(long)]
    pub connection: Option<String>,
}

#[derive(Debug, Args)]
pub struct OpenArgs {
    /// Slack user IDs to open a conversation with (repeat or comma-separate)
    #[arg(long = "to", alias = "users", required = true, value_delimiter = ',')]
    pub users: Vec<String>,
    /// Slack connection to use
    #[arg(long)]
    pub connection: Option<String>,
}

#[derive(Debug, Args)]
pub struct DownloadArgs {
    /// Message ID (void internal ID or external ID)
    pub message_id: String,
    /// Output file path (single file, `-` for stdout), or output directory (multiple files)
    #[arg(long)]
    pub out: String,
    /// Download only the file at this index (0-based) instead of all files
    #[arg(long)]
    pub file_index: Option<usize>,
    /// Slack connection to use
    #[arg(long)]
    pub connection: Option<String>,
}
