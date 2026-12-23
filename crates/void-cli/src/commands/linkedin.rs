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
            convert: None,
        }
    }
}

/// Download the attachments of a LinkedIn message.
pub(crate) async fn download(
    msg: &void_core::models::Message,
    out: &str,
    index: Option<usize>,
    connection: Option<&str>,
) -> anyhow::Result<()> {
    let cfg = crate::context::config();
    let id = connection.unwrap_or(&msg.connection_id);
    let connection = cfg
        .find_connection(id)
        .ok_or_else(|| anyhow::anyhow!("Connection '{id}' not found."))?;
    if connection.connector_type.as_str() != void_linkedin::CONNECTOR_ID {
        anyhow::bail!("Connection '{id}' is not a LinkedIn connection.");
    }
    if crate::connectors::linkedin::is_browser_mode(&connection.settings) {
        let store_path = crate::context::store_path();
        let connector =
            crate::connectors::linkedin::build_native(connection, &store_path, &cfg.sync);
        return download_native(&connector, msg, out, index).await;
    }
    if index.is_some_and(|i| i > 0) {
        anyhow::bail!("LinkedIn messages of Unipile carry a single media file: --index must be 0");
    }
    let connector = crate::connectors::linkedin::build_linkedin(connection, &cfg.sync)?;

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

async fn download_native(
    connector: &void_linkedin::connector::native::NativeLinkedInConnector,
    msg: &void_core::models::Message,
    out: &str,
    index: Option<usize>,
) -> anyhow::Result<()> {
    let empty = serde_json::Value::Null;
    let metadata = msg.metadata.as_ref().unwrap_or(&empty);
    let attachments = metadata["attachments"].as_array();
    let count = attachments.map_or(0, Vec::len);
    if count == 0 {
        anyhow::bail!("Message has no attachments.");
    }
    if index.is_some_and(|i| i >= count) {
        anyhow::bail!("No attachment at that index (message has {count}).");
    }
    if let Some(index) = index.or((count == 1).then_some(0)) {
        let bytes = connector.download(metadata, index).await?;
        crate::commands::write_download(out, &bytes)?;
        return crate::output::emit_download(out, bytes.len());
    }
    let mut files = Vec::new();
    for index in 0..count {
        let name = metadata["attachments"][index]["filename"].as_str();
        let name = name.unwrap_or("attachment").to_string();
        files.push((name, connector.download(metadata, index).await));
    }
    crate::commands::download::save_numbered(out, files)
}
