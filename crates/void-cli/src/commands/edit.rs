use clap::Args;
use tracing::info;

use crate::service::writes::{self, EditParams};

/// `void edit` parameters. The MCP `edit` tool has one more, `connection`.
#[derive(Debug, Clone, Args)]
pub struct EditArgs {
    /// ID of the message to edit, or Slack permalink
    pub message_id: String,
    /// New text, in place of the current one
    #[arg(long)]
    pub message: String,
}

pub async fn run(args: &EditArgs) -> anyhow::Result<()> {
    info!(message_id = %args.message_id, "edit");
    let db = crate::context::open_db()?;
    let params = EditParams {
        message_id: &args.message_id,
        message: &args.message,
        connection: None,
        action: "edit",
    };
    let store_path = crate::context::store_path();
    let msg = writes::edit(&db, crate::context::config(), &store_path, params).await?;
    eprintln!("Message edited.");
    crate::output::emit(serde_json::json!({ "message_id": msg.id, "edited": true }))
}
