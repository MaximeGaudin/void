use clap::Args;
use schemars::JsonSchema;
use serde::Deserialize;
use tracing::debug;

use crate::commands::pagination;

use crate::service::reads::{self, SearchQuery};

/// `void search` parameters, also the MCP `search` tool's.
#[derive(Debug, Clone, Args, Deserialize, JsonSchema)]
pub struct SearchArgs {
    /// Search query
    pub query: String,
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
    /// Include results from muted conversations
    #[arg(long)]
    #[serde(default)]
    pub include_muted: bool,
}

impl SearchArgs {
    pub fn query(&self) -> SearchQuery<'_> {
        SearchQuery {
            query: &self.query,
            connection: self.connection.as_deref(),
            connector: self.connector.as_deref(),
            size: self.size,
            page: self.page,
            include_muted: self.include_muted,
        }
    }
}

pub fn run(args: &SearchArgs, enrich_context: bool) -> anyhow::Result<()> {
    debug!(query = %args.query, connection = ?args.connection, connector = ?args.connector, size = args.size, page = args.page, "search");
    let db = crate::context::open_db()?;
    let value = reads::search(&db, &args.query(), enrich_context)?;
    crate::output::emit_envelope(&value)
}
