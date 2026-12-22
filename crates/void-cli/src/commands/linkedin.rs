use clap::{Args, Subcommand};
use tracing::debug;

#[derive(Debug, Args)]
pub struct LinkedInArgs {
    #[command(subcommand)]
    pub command: LinkedInCommand,
}

#[derive(Debug, Subcommand)]
pub enum LinkedInCommand {
    /// Download media (hidden alias of `void download`)
    #[command(hide = true)]
    Download(DownloadArgs),
}

#[derive(Debug, Args)]
pub struct DownloadArgs {
    /// Message ID (void internal ID or external ID)
    pub message_id: String,
    /// Output file path (`-` or `/dev/stdout` for stdout)
    #[arg(long)]
    pub out: String,
    /// LinkedIn connection to use
    #[arg(long)]
    pub connection: Option<String>,
}

pub async fn run(args: &LinkedInArgs) -> anyhow::Result<()> {
    match &args.command {
        LinkedInCommand::Download(a) => run_download(a).await,
    }
}

/// `void linkedin download`: hidden alias of `void download`.
async fn run_download(args: &DownloadArgs) -> anyhow::Result<()> {
    crate::commands::download::run_for("linkedin", &args.generic()).await
}

impl DownloadArgs {
    /// The `void download` command this hidden alias stands for.
    pub fn generic(&self) -> crate::commands::download::DownloadArgs {
        crate::commands::download::DownloadArgs {
            message_id: self.message_id.clone(),
            out: self.out.clone(),
            index: None,
            connection: self.connection.clone(),
        }
    }
}

/// Download the attachment of a LinkedIn message (via Unipile).
pub(crate) async fn download(
    msg: &void_core::models::Message,
    out: &str,
    connection: Option<&str>,
) -> anyhow::Result<()> {
    let cfg = crate::context::void_config();
    let meta = msg
        .metadata
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("Message has no media metadata."))?;

    let unipile_message_id = meta["message_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Missing message_id in metadata."))?;
    let attachment_id = meta["attachment_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("Missing attachment_id in metadata."))?;

    let id = super::resolve::resolve_forward_connection(connection, &msg.connection_id);
    let connection = cfg
        .find_connection(id)
        .ok_or_else(|| anyhow::anyhow!("Connection '{id}' not found."))?;
    if connection.connector_type.as_str() != void_linkedin::CONNECTOR_ID {
        anyhow::bail!("Connection '{id}' is not a LinkedIn connection.");
    }
    let connector = crate::connectors::linkedin::build_linkedin(connection, &cfg.sync)?;

    debug!(
        message_id = %unipile_message_id,
        attachment_id,
        "downloading LinkedIn attachment"
    );

    let bytes = connector
        .download_media(unipile_message_id, attachment_id)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    crate::commands::write_download(out, &bytes)?;
    crate::output::emit_download(out, bytes.len())
}
