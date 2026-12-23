use std::path::Path;

use clap::{Args, ValueEnum};
use schemars::JsonSchema;
use serde::Deserialize;
use tracing::debug;
use void_core::config::VoidConfig;
use void_core::db::Database;

use crate::commands::pagination;

use crate::service::reads::{self, MessagesQuery};
use crate::service::threads;

/// The order messages are listed in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Order {
    /// Oldest first
    #[default]
    Asc,
    /// Newest first: the first page holds the last messages
    Desc,
}

/// `void messages` parameters, also the MCP `messages` tool's.
#[derive(Debug, Clone, Args, Deserialize, JsonSchema)]
pub struct MessagesArgs {
    /// Conversation ID, connector name, or Slack message link. Not needed with
    /// a message ID in --before, --after, --around or --thread
    #[arg(required_unless_present_any = ["before", "after", "around", "thread"])]
    pub target: Option<String>,
    /// Show messages since this local day (YYYY-MM-DD, today, ...) or time
    #[arg(long, value_parser = crate::commands::time_args::bound_arg)]
    pub since: Option<String>,
    /// Show messages until this local day, inclusive (YYYY-MM-DD, today, ...) or time
    #[arg(long, value_parser = crate::commands::time_args::bound_arg)]
    pub until: Option<String>,
    /// Maximum number of results to return
    #[arg(
        short = 'n',
        long = "limit",
        alias = "size",
        default_value_t = pagination::DEFAULT_MESSAGES_LIMIT,
        value_parser = pagination::limit_arg
    )]
    #[serde(default = "pagination::default_messages_limit", alias = "limit")]
    pub size: i64,
    /// Page number (1-based)
    #[arg(long, default_value = "1", value_parser = pagination::page_arg)]
    #[serde(default = "pagination::default_page")]
    pub page: i64,
    /// Order of the messages. `desc`: newest first, so that the first page
    /// holds the last messages
    #[arg(long, value_enum, default_value_t)]
    #[serde(default)]
    pub order: Order,
    /// Only the messages just before this message ID, to page backwards
    #[arg(long, value_name = "MESSAGE_ID", conflicts_with_all = ["after", "around", "page"])]
    pub before: Option<String>,
    /// Only the messages just after this message ID, to page forwards
    #[arg(long, value_name = "MESSAGE_ID", conflicts_with_all = ["around", "page"])]
    pub after: Option<String>,
    /// This message ID, with half of --limit on each side
    #[arg(long, value_name = "MESSAGE_ID", conflicts_with_all = ["page", "since", "until"])]
    pub around: Option<String>,
    /// Every message of the thread that holds this message ID: a Slack or
    /// Gmail thread, the comments of a post
    #[arg(
        long,
        value_name = "MESSAGE_ID",
        conflicts_with_all = [
            "target", "before", "after", "around", "since", "until", "size", "page",
        ]
    )]
    pub thread: Option<String>,
    /// With --thread: first read the thread from Slack or Gmail and store what
    /// is missing
    #[arg(long, requires = "thread", conflicts_with = "target")]
    #[serde(default)]
    pub live: bool,
    /// Put names in place of the mentions in the bodies: @Alice for <@U012AB3CD>
    #[arg(long)]
    #[serde(default = "crate::output::default_true")]
    pub resolve_mentions: bool,
}

impl MessagesArgs {
    pub fn query(&self) -> MessagesQuery<'_> {
        MessagesQuery {
            target: self.target.as_deref(),
            since: self.since.as_deref(),
            until: self.until.as_deref(),
            size: self.size,
            page: self.page,
            order: self.order,
            before: self.before.as_deref(),
            after: self.after.as_deref(),
            around: self.around.as_deref(),
            thread: self.thread.as_deref(),
            resolve_mentions: self.resolve_mentions,
        }
    }

    /// List messages: the one call behind `void messages` and the MCP
    /// `messages` tool. `db` must be writable with `live`.
    pub async fn execute(
        &self,
        db: &Database,
        cfg: &VoidConfig,
        store_path: &Path,
        enrich_context: bool,
    ) -> anyhow::Result<serde_json::Value> {
        let query = self.query();
        reads::check_messages_query(&query)?;
        let Some(thread) = &self.thread else {
            anyhow::ensure!(!self.live, "live needs thread, the ID of a message");
            return reads::messages(db, &query, enrich_context);
        };
        let fetched = match self.live {
            true => Some(threads::fetch(db, cfg, store_path, thread).await?),
            false => None,
        };
        threads::read(db, thread, self.order, self.resolve_mentions, fetched)
    }
}

pub async fn run(args: &MessagesArgs, enrich_context: bool) -> anyhow::Result<()> {
    debug!(target = ?args.target, size = args.size, page = args.page, "messages");
    let db = if args.live {
        crate::context::open_db_writable()?
    } else {
        crate::context::open_db()?
    };
    let (cfg, store_path) = (crate::context::config(), crate::context::store_path());
    let value = args.execute(&db, cfg, &store_path, enrich_context).await?;
    crate::output::emit_envelope(&value)
}

/// `void message <ids...>`: read messages by ID.
#[derive(Debug, Args)]
pub struct MessageArgs {
    /// Message IDs (void ID, external ID, or Slack link), one or more
    #[arg(required = true)]
    pub message_ids: Vec<String>,
    /// Put names in place of the mentions in the bodies: @Alice for <@U012AB3CD>
    #[arg(long)]
    pub resolve_mentions: bool,
}

pub fn run_by_id(args: &MessageArgs, enrich_context: bool) -> anyhow::Result<()> {
    debug!(count = args.message_ids.len(), "message");
    let db = crate::context::open_db()?;
    let value = reads::messages_by_id(
        &db,
        &args.message_ids,
        enrich_context,
        args.resolve_mentions,
    )?;
    crate::output::emit_envelope(&value)
}
