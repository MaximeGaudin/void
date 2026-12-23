use clap::Args;
use schemars::JsonSchema;
use serde::Deserialize;
use tracing::debug;

/// `void members` parameters, also the MCP `members` tool's.
#[derive(Debug, Clone, Args, Deserialize, JsonSchema)]
pub struct MembersArgs {
    /// Conversation ID, as `void conversations` and `void channels` give it
    pub conversation: String,
}

pub async fn run(args: &MembersArgs) -> anyhow::Result<()> {
    debug!(conversation = %args.conversation, "members");
    let db = crate::context::open_db()?;
    let (cfg, store_path) = (crate::context::config(), crate::context::store_path());
    let value = crate::service::members::members(&db, cfg, &store_path, &args.conversation).await?;
    crate::output::emit_envelope(&value)
}
