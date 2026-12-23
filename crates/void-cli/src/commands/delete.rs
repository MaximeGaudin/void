use std::path::Path;

use clap::Args;
use schemars::JsonSchema;
use serde::Deserialize;
use tracing::info;
use void_core::config::VoidConfig;
use void_core::db::Database;

use crate::service::writes::{self, DeleteParams};

/// `void delete` parameters, also the MCP `delete` tool's.
#[derive(Debug, Clone, Args, Deserialize, JsonSchema)]
pub struct DeleteArgs {
    /// ID of the message to delete, or Slack permalink
    pub message_id: String,
    /// Only for you: the others keep it. Telegram private chats and small
    /// groups only
    #[arg(long)]
    #[serde(default)]
    pub for_me: bool,
}

impl DeleteArgs {
    /// Delete: the one call behind `void delete` and the MCP `delete` tool.
    pub async fn execute(
        &self,
        db: &Database,
        cfg: &VoidConfig,
        store_path: &Path,
    ) -> anyhow::Result<serde_json::Value> {
        let params = DeleteParams {
            message_id: &self.message_id,
            for_me: self.for_me,
        };
        let msg = writes::delete(db, cfg, store_path, params).await?;
        Ok(serde_json::json!({
            "message_id": msg.id,
            "deleted": true,
            "for_me": self.for_me,
        }))
    }
}

pub async fn run(args: &DeleteArgs) -> anyhow::Result<()> {
    info!(message_id = %args.message_id, for_me = args.for_me, "delete");
    let db = crate::context::open_db()?;
    let data = args
        .execute(&db, crate::context::config(), &crate::context::store_path())
        .await?;
    if args.for_me {
        eprintln!("Message deleted for you.");
    } else {
        eprintln!("Message deleted for everyone.");
    }
    crate::output::emit(data)
}
