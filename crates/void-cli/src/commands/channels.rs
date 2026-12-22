use clap::Args;
use schemars::JsonSchema;
use serde::Deserialize;
use tracing::debug;

use crate::commands::pagination;

use crate::service::reads::{self, ChannelsQuery};

/// `void channels` parameters, also the MCP `channels` tool's.
#[derive(Debug, Clone, Args, Deserialize, JsonSchema)]
pub struct ChannelsArgs {
    /// Search channels/groups by name (supports partial match)
    #[arg()]
    pub search: Option<String>,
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
        default_value_t = pagination::DEFAULT_DIRECTORY_LIMIT,
        value_parser = pagination::limit_arg
    )]
    #[serde(default = "pagination::default_directory_limit", alias = "limit")]
    pub size: i64,
    /// Page number (1-based)
    #[arg(long, default_value = "1", value_parser = pagination::page_arg)]
    #[serde(default = "pagination::default_page")]
    pub page: i64,
    /// Include muted channels/groups
    #[arg(long)]
    #[serde(default)]
    pub include_muted: bool,
}

impl ChannelsArgs {
    pub fn query(&self) -> ChannelsQuery<'_> {
        ChannelsQuery {
            search: self.search.as_deref(),
            connection: self.connection.as_deref(),
            connector: self.connector.as_deref(),
            size: self.size,
            page: self.page,
            include_muted: self.include_muted,
        }
    }
}

pub fn run(args: &ChannelsArgs) -> anyhow::Result<()> {
    debug!(search = ?args.search, connection = ?args.connection, connector = ?args.connector, size = args.size, page = args.page, "channels");
    let db = crate::context::open_db()?;
    let value = reads::channels(&db, &args.query())?;
    crate::output::emit_envelope(&value)
}
