use std::path::Path;

use clap::Args;
use schemars::JsonSchema;
use serde::Deserialize;
use tracing::info;
use void_core::config::VoidConfig;
use void_core::db::Database;

use crate::service::read_state;

/// `void read` parameters, also the MCP `read` tool's.
#[derive(Debug, Clone, Args, Deserialize, JsonSchema)]
pub struct ReadArgs {
    /// Message or conversation IDs (one or more). A conversation is read up to
    /// the message given; with its own ID, all of it
    #[arg(required = true)]
    pub ids: Vec<String>,
}

/// `void unread` parameters, also the MCP `unread` tool's.
#[derive(Debug, Clone, Args, Deserialize, JsonSchema)]
pub struct UnreadArgs {
    /// Message or conversation IDs (one or more). A conversation is unread
    /// from the message given on; with its own ID, from the last one received
    #[arg(required = true)]
    pub ids: Vec<String>,
}

impl ReadArgs {
    /// The one call behind `void read` and the MCP `read` tool. Returns the
    /// result envelope.
    pub async fn execute(
        &self,
        db: &Database,
        cfg: &VoidConfig,
        store_path: &Path,
    ) -> anyhow::Result<serde_json::Value> {
        read_state::mark(db, cfg, store_path, &self.ids, false).await
    }
}

impl UnreadArgs {
    /// The one call behind `void unread` and the MCP `unread` tool.
    pub async fn execute(
        &self,
        db: &Database,
        cfg: &VoidConfig,
        store_path: &Path,
    ) -> anyhow::Result<serde_json::Value> {
        read_state::mark(db, cfg, store_path, &self.ids, true).await
    }
}

pub async fn run(args: &ReadArgs) -> anyhow::Result<()> {
    info!(count = args.ids.len(), "read");
    let db = crate::context::open_db()?;
    let (cfg, store) = (crate::context::config(), crate::context::store_path());
    crate::output::emit_envelope(&args.execute(&db, cfg, &store).await?)
}

pub async fn run_unread(args: &UnreadArgs) -> anyhow::Result<()> {
    info!(count = args.ids.len(), "unread");
    let db = crate::context::open_db()?;
    let (cfg, store) = (crate::context::config(), crate::context::store_path());
    crate::output::emit_envelope(&args.execute(&db, cfg, &store).await?)
}
