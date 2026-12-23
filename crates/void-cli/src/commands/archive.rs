use std::path::Path;

use clap::Args;
use schemars::JsonSchema;
use serde::Deserialize;
use tracing::debug;
use void_core::config::VoidConfig;
use void_core::db::Database;

use crate::service::writes::{self, ArchiveParams};

/// `void archive` parameters, also the MCP `archive` tool's.
#[derive(Debug, Clone, Args, Deserialize, JsonSchema)]
pub struct ArchiveArgs {
    /// Message IDs to archive (one or more)
    #[serde(default)]
    pub message_ids: Vec<String>,

    /// Archive all unarchived messages before this local day (YYYY-MM-DD)
    /// or time. Mutually exclusive with positional message IDs.
    #[arg(long, value_parser = crate::commands::time_args::bound_arg, conflicts_with = "message_ids")]
    pub before: Option<String>,

    /// Restrict --before to one connector
    #[arg(
        long,
        requires = "before",
        conflicts_with = "message_ids",
        value_parser = crate::output::connector_arg
    )]
    pub connector: Option<String>,
}

impl ArchiveArgs {
    /// Archive: the one call behind `void archive` and the MCP `archive`
    /// tool. Returns the result envelope.
    pub async fn execute(
        &self,
        db: &Database,
        cfg: &VoidConfig,
        store_path: &Path,
    ) -> anyhow::Result<serde_json::Value> {
        let params = ArchiveParams {
            message_ids: &self.message_ids,
            before: self.before.as_deref(),
            connector: self.connector.as_deref(),
        };
        writes::archive(db, cfg, store_path, params).await
    }
}

pub async fn run(args: &ArchiveArgs) -> anyhow::Result<()> {
    if args.before.is_some() && !args.message_ids.is_empty() {
        anyhow::bail!("--before cannot be combined with positional message IDs");
    }

    debug!(count = args.message_ids.len(), before = ?args.before, "archive");
    let cfg = crate::context::config();
    let db = crate::context::open_db()?;
    let store_path = crate::context::store_path();

    let value = args.execute(&db, cfg, &store_path).await?;
    crate::output::emit_envelope(&value)
}
