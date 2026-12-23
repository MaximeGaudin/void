use clap::Args;
use tracing::debug;

use crate::service::reads::{self, SlackSavedQuery};

#[derive(Debug, Args)]
pub struct SavedArgs {
    /// Filter by connection (partial match on connection_id)
    #[arg(long)]
    pub connection: Option<String>,
    /// Maximum number of results to return
    #[arg(
        short = 'n',
        long = "limit",
        alias = "size",
        default_value = "50",
        value_parser = crate::commands::pagination::limit_arg
    )]
    pub size: i64,
    /// Page number (1-based)
    #[arg(long, default_value = "1", value_parser = crate::commands::pagination::page_arg)]
    pub page: i64,
    /// Put names in place of the mentions in the bodies: @Alice for <@U012AB3CD>
    #[arg(long)]
    pub resolve_mentions: bool,
}

pub fn run(args: &SavedArgs) -> anyhow::Result<()> {
    debug!(
        connection = ?args.connection,
        size = args.size,
        page = args.page,
        "slack saved"
    );
    let db = crate::context::open_db()?;
    let query = SlackSavedQuery {
        connection: args.connection.as_deref(),
        size: args.size,
        page: args.page,
        resolve_mentions: args.resolve_mentions,
    };
    let value = reads::slack_saved(&db, &query)?;
    crate::output::emit_envelope(&value)
}
