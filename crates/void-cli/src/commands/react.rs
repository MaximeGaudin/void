use std::path::Path;

use clap::Args;
use schemars::JsonSchema;
use serde::Deserialize;
use tracing::info;
use void_core::config::VoidConfig;
use void_core::db::Database;

use crate::service::writes::{self, ReactParams};

/// `void react` parameters, also the MCP `react` tool's.
#[derive(Debug, Clone, Args, Deserialize, JsonSchema)]
pub struct ReactArgs {
    /// Message ID to react to
    pub message_id: String,
    /// Emoji character or short name ("👍", "thumbsup"); on Slack also a
    /// custom emoji of the workspace. Required unless --remove is given
    #[arg(long, required_unless_present = "remove")]
    pub emoji: Option<String>,
    /// Remove your reaction instead. Slack and LinkedIn also need --emoji, to
    /// know which one
    #[arg(long)]
    #[serde(default)]
    pub remove: bool,
}

impl ReactArgs {
    /// React: the one call behind `void react` and the MCP `react` tool.
    pub async fn execute(
        &self,
        db: &Database,
        cfg: &VoidConfig,
        store_path: &Path,
    ) -> anyhow::Result<serde_json::Value> {
        let params = ReactParams {
            message_id: &self.message_id,
            emoji: self.emoji.as_deref(),
            remove: self.remove,
            connection: None,
        };
        let reacted = writes::react(db, cfg, store_path, params).await?;
        let mut row = serde_json::json!({
            "message_id": reacted.message_id,
            "emoji": self.emoji,
            "removed": self.remove,
        });
        if let Some(remote) = &reacted.remote {
            remote.describe(&mut row, store_path);
        }
        Ok(row)
    }
}

pub async fn run(args: &ReactArgs) -> anyhow::Result<()> {
    info!(message_id = %args.message_id, remove = args.remove, "react");
    let db = crate::context::open_db()?;
    let data = args
        .execute(&db, crate::context::config(), &crate::context::store_path())
        .await?;
    if let Some(note) = data["note"].as_str() {
        eprintln!("Reaction kept for later: {note}");
    } else if args.remove {
        eprintln!("Reaction removed.");
    } else {
        eprintln!("Reaction sent.");
    }
    crate::output::emit(data)
}
