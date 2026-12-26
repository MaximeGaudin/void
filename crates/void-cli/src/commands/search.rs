use clap::{Args, ValueEnum};
use schemars::JsonSchema;
use serde::Deserialize;
use tracing::debug;
use void_core::db::{Attached, SearchSort};
use void_core::models::ConversationKind;

use crate::commands::pagination;

use crate::service::reads::{self, SearchQuery};

/// What `--has` looks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
pub enum HasArg {
    File,
    Image,
    Link,
}

/// Values of `--kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
pub enum KindArg {
    Dm,
    Group,
    Channel,
    Thread,
    #[value(name = "self")]
    #[serde(rename = "self")]
    SelfChat,
}

/// Values of `--sort`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
pub enum SortArg {
    Relevance,
    Date,
    Oldest,
}

/// `void search` parameters, also the MCP `search` tool's.
#[derive(Debug, Clone, Args, Deserialize, JsonSchema)]
pub struct SearchArgs {
    /// Words to find, "exact phrases", -word to exclude, OR between two words. Optional with a filter
    pub query: Option<String>,
    /// The last word may be the start of a longer one (search as you type)
    #[arg(long)]
    #[serde(default)]
    pub prefix: bool,
    /// Filter by connection (partial match on connection_id)
    #[arg(long)]
    pub connection: Option<String>,
    #[arg(long, help = crate::output::CONNECTOR_FILTER_HELP, value_parser = crate::output::connector_arg)]
    #[schemars(description = "Filter by connector (slack, gmail, whatsapp, etc.)")]
    pub connector: Option<String>,
    /// Sent by this person: words of the name, address or ID
    #[arg(long, value_name = "NAME|ADDRESS|ID")]
    pub from: Option<String>,
    /// Sent by you
    #[arg(long)]
    #[serde(default)]
    pub from_me: bool,
    /// Sent to this person: a recipient of an email, or your messages in a private conversation
    #[arg(long, value_name = "NAME|ADDRESS|ID")]
    pub to: Option<String>,
    /// In this conversation (ID), even if it is muted
    #[arg(long, value_name = "ID")]
    pub conversation: Option<String>,
    /// Sent since this local day (YYYY-MM-DD, today, ...) or time
    #[arg(long, value_parser = crate::commands::time_args::bound_arg)]
    pub since: Option<String>,
    /// Sent until this local day, inclusive (YYYY-MM-DD, today, ...) or time
    #[arg(long, value_parser = crate::commands::time_args::bound_arg)]
    pub until: Option<String>,
    /// With an attached file (any type), an image or a link; all of them when several are given
    #[arg(long, value_enum, value_delimiter = ',')]
    #[serde(default)]
    pub has: Vec<HasArg>,
    /// With an attached file whose name contains this text
    #[arg(long, value_name = "TEXT")]
    pub file_name: Option<String>,
    /// Archived messages only
    #[arg(long, conflicts_with = "inbox")]
    #[serde(default)]
    pub archived: bool,
    /// Messages of the inbox (not archived) only
    #[arg(long)]
    #[serde(default)]
    pub inbox: bool,
    /// In a conversation of this kind
    #[arg(long, value_enum)]
    pub kind: Option<KindArg>,
    /// Best match, newest (date) or oldest first (default: relevance with a query, else date)
    #[arg(long, value_enum)]
    pub sort: Option<SortArg>,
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
    /// Include results from muted conversations
    #[arg(long)]
    #[serde(default)]
    pub include_muted: bool,
    /// Put names in place of the mentions in the bodies: @Alice for <@U012AB3CD>
    #[arg(long)]
    #[serde(default = "crate::output::default_true")]
    pub resolve_mentions: bool,
}

impl SearchArgs {
    pub fn query(&self) -> SearchQuery<'_> {
        SearchQuery {
            query: self.query.as_deref(),
            prefix: self.prefix,
            connection: self.connection.as_deref(),
            connector: self.connector.as_deref(),
            from: self.from.as_deref(),
            from_me: self.from_me,
            to: self.to.as_deref(),
            conversation: self.conversation.as_deref(),
            since: self.since.as_deref(),
            until: self.until.as_deref(),
            has: self
                .has
                .iter()
                .map(|h| match h {
                    HasArg::File => Attached::File,
                    HasArg::Image => Attached::Image,
                    HasArg::Link => Attached::Link,
                })
                .collect(),
            file_name: self.file_name.as_deref(),
            archived: self.archived,
            inbox: self.inbox,
            kind: self.kind.map(|k| match k {
                KindArg::Dm => ConversationKind::Dm,
                KindArg::Group => ConversationKind::Group,
                KindArg::Channel => ConversationKind::Channel,
                KindArg::Thread => ConversationKind::Thread,
                KindArg::SelfChat => ConversationKind::SelfChat,
            }),
            sort: self.sort.map(|s| match s {
                SortArg::Relevance => SearchSort::Relevance,
                SortArg::Date => SearchSort::Date,
                SortArg::Oldest => SearchSort::Oldest,
            }),
            size: self.size,
            page: self.page,
            include_muted: self.include_muted,
            resolve_mentions: self.resolve_mentions,
        }
    }
}

pub fn run(args: &SearchArgs, enrich_context: bool) -> anyhow::Result<()> {
    debug!(?args, "search");
    let db = crate::context::open_db()?;
    let value = reads::search(&db, &args.query(), enrich_context)?;
    crate::output::emit_envelope(&value)
}
