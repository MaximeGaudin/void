use clap::Args;
use schemars::JsonSchema;
use serde::Deserialize;
use tracing::debug;

use crate::commands::pagination;

use crate::service::reads::{self, MessagesQuery};

/// `void messages` parameters, also the MCP `messages` tool's.
#[derive(Debug, Clone, Args, Deserialize, JsonSchema)]
pub struct MessagesArgs {
    /// Conversation ID, connector name, or Slack message link
    pub target: String,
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
}

impl MessagesArgs {
    pub fn query(&self) -> MessagesQuery<'_> {
        MessagesQuery {
            target: &self.target,
            since: self.since.as_deref(),
            until: self.until.as_deref(),
            size: self.size,
            page: self.page,
        }
    }
}

pub fn run(args: &MessagesArgs, enrich_context: bool) -> anyhow::Result<()> {
    debug!(target = %args.target, size = args.size, page = args.page, "messages");
    let db = crate::context::open_db()?;
    let value = reads::messages(&db, &args.query(), enrich_context)?;
    crate::output::emit_envelope(&value)
}
