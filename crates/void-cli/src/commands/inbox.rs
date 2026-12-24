use clap::Args;
use schemars::JsonSchema;
use serde::Deserialize;
use tracing::debug;

use crate::commands::pagination;

use crate::service::reads::{self, ConversationsQuery, InboxQuery};

/// `void inbox` parameters, also the MCP `inbox` tool's (one definition,
/// so CLI and MCP defaults cannot drift).
#[derive(Debug, Clone, Args, Deserialize, JsonSchema)]
pub struct InboxArgs {
    /// Filter by connection (partial match on connection_id)
    #[arg(long)]
    pub connection: Option<String>,
    #[arg(long, help = crate::output::CONNECTOR_FILTER_HELP, value_parser = crate::output::connector_arg)]
    #[schemars(description = "Filter by connector (slack, gmail, whatsapp, etc.)")]
    pub connector: Option<String>,
    /// Maximum number of results to return
    #[arg(
        short = 'n',
        long = "limit",
        alias = "size",
        default_value_t = pagination::DEFAULT_LIMIT,
        value_parser = pagination::limit_arg
    )]
    #[serde(default = "pagination::default_limit", alias = "limit")]
    pub size: i64,
    /// Page number (1-based)
    #[arg(long, default_value = "1", value_parser = pagination::page_arg)]
    #[serde(default = "pagination::default_page")]
    pub page: i64,
    /// Include archived messages
    #[arg(long)]
    #[serde(default)]
    pub all: bool,
    /// Include messages from muted conversations
    #[arg(long)]
    #[serde(default)]
    pub include_muted: bool,
    /// Only what is unread. What void does not know about (`is_read` null) is
    /// left out
    #[arg(long)]
    #[serde(default)]
    pub unread: bool,
    /// Only the messages that mention you, or a user group you are in
    #[arg(long)]
    #[serde(default)]
    pub mentions_me: bool,
    /// Put names in place of the mentions in the bodies: @Alice for <@U012AB3CD>
    #[arg(long)]
    #[serde(default = "crate::output::default_true")]
    pub resolve_mentions: bool,
}

/// `void conversations` parameters, also the MCP `conversations` tool's.
#[derive(Debug, Clone, Args, Deserialize, JsonSchema)]
pub struct ConversationsArgs {
    /// Filter by connection (partial match on connection_id)
    #[arg(long)]
    pub connection: Option<String>,
    #[arg(long, help = crate::output::CONNECTOR_FILTER_HELP, value_parser = crate::output::connector_arg)]
    #[schemars(description = "Filter by connector (slack, gmail, whatsapp, etc.)")]
    pub connector: Option<String>,
    /// Maximum number of results to return
    #[arg(
        short = 'n',
        long = "limit",
        alias = "size",
        default_value_t = pagination::DEFAULT_LIMIT,
        value_parser = pagination::limit_arg
    )]
    #[serde(default = "pagination::default_limit", alias = "limit")]
    pub size: i64,
    /// Page number (1-based)
    #[arg(long, default_value = "1", value_parser = pagination::page_arg)]
    #[serde(default = "pagination::default_page")]
    pub page: i64,
    /// Ignored (conversations are listed whether archived or not); kept so
    /// `void conversations --all` still parses
    #[arg(long, hide = true)]
    #[serde(skip)]
    pub all: bool,
    /// Include muted conversations
    #[arg(long)]
    #[serde(default)]
    pub include_muted: bool,
    /// Only conversations with unread messages. Those void does not know about
    /// (`unread_count` null) are left out
    #[arg(long)]
    #[serde(default)]
    pub unread: bool,
}

impl InboxArgs {
    pub fn query(&self) -> InboxQuery<'_> {
        InboxQuery {
            connection: self.connection.as_deref(),
            connector: self.connector.as_deref(),
            size: self.size,
            page: self.page,
            all: self.all,
            include_muted: self.include_muted,
            unread: self.unread,
            mentions_me: self.mentions_me,
            resolve_mentions: self.resolve_mentions,
        }
    }
}

impl ConversationsArgs {
    pub fn query(&self) -> ConversationsQuery<'_> {
        ConversationsQuery {
            connection: self.connection.as_deref(),
            connector: self.connector.as_deref(),
            size: self.size,
            page: self.page,
            include_muted: self.include_muted,
            unread: self.unread,
        }
    }
}

pub fn run(args: &InboxArgs, enrich_context: bool) -> anyhow::Result<()> {
    debug!(connection = ?args.connection, connector = ?args.connector, size = args.size, page = args.page, all = args.all, "inbox");
    let db = crate::context::open_db()?;
    crate::connectors::linkedin::warn_api_changes(crate::context::config(), &db);
    crate::service::scheduled::warn_not_sent(&db, crate::context::config());
    let value = reads::inbox(&db, &args.query(), enrich_context)?;
    crate::output::emit_envelope(&value)
}

pub fn run_conversations(args: &ConversationsArgs) -> anyhow::Result<()> {
    debug!(connection = ?args.connection, connector = ?args.connector, size = args.size, page = args.page, "inbox conversations");
    let db = crate::context::open_db()?;
    let value = reads::conversations(&db, &args.query())?;
    crate::output::emit_envelope(&value)
}
