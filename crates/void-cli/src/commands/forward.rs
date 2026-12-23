use std::path::Path;

use clap::Args;
use schemars::JsonSchema;
use serde::Deserialize;
use tracing::info;
use void_core::config::VoidConfig;
use void_core::db::Database;

use crate::service::writes::{self, ForwardParams};

/// `void forward` parameters, also the MCP `forward` tool's.
#[derive(Debug, Clone, Default, Args, Deserialize, JsonSchema)]
pub struct ForwardArgs {
    /// Message ID to forward
    pub message_id: String,
    /// Recipient (email address, Slack channel/user ID, etc.)
    #[arg(long)]
    pub to: String,
    /// Optional comment to include above the forwarded message
    #[arg(long)]
    pub comment: Option<String>,
    /// Append the account's Gmail signature (gmail only).
    /// Pass a comment/body without an existing signature — re-appending doubles it.
    #[arg(long)]
    #[serde(default)]
    pub signature: bool,
    /// Send-as alias whose signature to use (requires --signature; gmail only).
    #[arg(long, requires = "signature")]
    pub signature_from: Option<String>,
    /// Cc recipient(s), repeat or comma-separate (gmail only)
    #[arg(long, value_delimiter = ',')]
    #[serde(default, deserialize_with = "crate::output::de_list")]
    #[schemars(with = "Option<String>", transform = crate::output::no_schema_default)]
    pub cc: Vec<String>,
    /// Bcc recipient(s), repeat or comma-separate (gmail only)
    #[arg(long, value_delimiter = ',')]
    #[serde(default, deserialize_with = "crate::output::de_list")]
    #[schemars(with = "Option<String>", transform = crate::output::no_schema_default)]
    pub bcc: Vec<String>,
    /// Must be the message's own connection (kept for the former
    /// `void slack|telegram|gmail forward --connection`; a message is always
    /// forwarded from its own account). Not an MCP parameter.
    #[arg(long, hide = true)]
    #[serde(skip)]
    pub connection: Option<String>,
}

impl ForwardArgs {
    /// Forward the message: the one call behind `void forward` and the MCP
    /// `forward` tool. Returns the id of the forwarded message.
    pub async fn execute(
        &self,
        db: &Database,
        cfg: &VoidConfig,
        store_path: &Path,
    ) -> anyhow::Result<String> {
        let cc = crate::output::join_list(&self.cc);
        let bcc = crate::output::join_list(&self.bcc);
        let params = ForwardParams {
            message_id: &self.message_id,
            to: &self.to,
            comment: self.comment.as_deref(),
            signature: self.signature,
            signature_from: self.signature_from.as_deref(),
            cc: cc.as_deref(),
            bcc: bcc.as_deref(),
        };
        let id = writes::forward(db, cfg, store_path, params).await?;
        crate::service::journal::object(&id);
        Ok(id)
    }
}

/// The connector-specific spellings (`void slack|telegram|gmail forward`,
/// hidden aliases): the generic forward, for a message of `connector`.
/// `--connection` may only name the message's own connection.
pub(crate) async fn run_for(connector: &str, args: &ForwardArgs) -> anyhow::Result<()> {
    // Guard first, as `void forward` does: no lookup for a refused agent.
    crate::service::guard::check_outbound_lists(
        crate::context::config(),
        "forward",
        &[
            Some(&args.to),
            crate::output::join_list(&args.cc).as_deref(),
            crate::output::join_list(&args.bcc).as_deref(),
        ],
    )?;
    let db = crate::context::open_db()?;
    super::download::message_for(&db, &args.message_id, connector)?;
    run(args).await
}

pub async fn run(args: &ForwardArgs) -> anyhow::Result<()> {
    info!(message_id = %args.message_id, to = %args.to, "forward");
    let cfg = crate::context::config();
    let db = crate::context::open_db()?;
    let store_path = crate::context::store_path();
    if let Some(c) = args.connection.as_deref() {
        let msg = super::resolve::resolve_message(&db, &args.message_id)?;
        if c != msg.connection_id {
            anyhow::bail!(
                "Message {} belongs to connection '{}', not '{c}': a message is forwarded from its own account.",
                args.message_id,
                msg.connection_id
            );
        }
    }

    let fwd_id = args.execute(&db, cfg, &store_path).await?;
    eprintln!("Message forwarded (id: {fwd_id})");
    crate::output::emit(crate::output::outbound_data(&fwd_id, None))
}
