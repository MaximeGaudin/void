use clap::{Args, Subcommand};
use void_core::sync::is_daemon_running;

use crate::commands::connector_factory::build_whatsapp_connector_for_cli;

#[derive(Debug, Args)]
pub struct WhatsAppArgs {
    #[command(subcommand)]
    pub command: WhatsAppCommand,
}

#[derive(Debug, Subcommand)]
pub enum WhatsAppCommand {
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
    /// WhatsApp connection to use
    #[arg(long)]
    pub connection: Option<String>,
}

pub async fn run(args: &WhatsAppArgs) -> anyhow::Result<()> {
    match &args.command {
        WhatsAppCommand::Download(a) => run_download(a).await,
    }
}

/// `void whatsapp download`: hidden alias of `void download`.
async fn run_download(args: &DownloadArgs) -> anyhow::Result<()> {
    crate::commands::download::run_for("whatsapp", &args.generic()).await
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

/// Download the media of a WhatsApp message, through the daemon when it
/// runs (it holds the session), directly otherwise.
pub(crate) async fn download(
    msg: &void_core::models::Message,
    out: &str,
    connection: Option<&str>,
) -> anyhow::Result<()> {
    let cfg = crate::context::config();
    let meta = msg
        .metadata
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("Message has no media metadata."))?;

    let direct_path = meta["direct_path"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("No direct_path in metadata — not a media message."))?;
    let media_key = meta["media_key"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("No media_key in metadata."))?;
    let file_sha256 = meta["file_sha256"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("No file_sha256 in metadata."))?;
    let file_enc_sha256 = meta["file_enc_sha256"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("No file_enc_sha256 in metadata."))?;
    let file_length = meta["file_size"].as_u64().unwrap_or(0);
    let media_type = meta["media_type"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("No media_type in metadata."))?;

    let connection = connection.unwrap_or(&msg.connection_id);
    let connector = build_whatsapp_connector_for_cli(Some(connection), cfg)?;
    let store_path = crate::context::store_path();
    let connection_id = void_core::connector::Connector::connection_id(&connector);

    eprintln!(
        "Downloading {} ({} bytes) from WhatsApp...",
        media_type, file_length
    );

    let params = void_whatsapp::rpc::RpcDownloadParams {
        direct_path: direct_path.to_string(),
        media_key: media_key.to_string(),
        file_sha256: file_sha256.to_string(),
        file_enc_sha256: file_enc_sha256.to_string(),
        file_length,
        media_type: media_type.to_string(),
    };

    if void_core::store::is_stdout_path(out) {
        // Bytes path: only stdout needs the media in memory.
        let data = if is_daemon_running(&store_path) {
            void_whatsapp::rpc::download_media(&store_path, connection_id, params)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?
        } else {
            connector
                .download_media(
                    direct_path,
                    media_key,
                    file_sha256,
                    file_enc_sha256,
                    file_length,
                    media_type,
                )
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?
        };
        crate::commands::write_download(out, &data)?;
        return crate::output::emit_download(out, data.len());
    }

    // A file: the media is streamed to disk (through a 0600 part file)
    // instead of being held in memory, base64-encoded by the daemon.
    let target = crate::commands::prepare_download_file(out)?;
    let bytes = if is_daemon_running(&store_path) {
        void_whatsapp::rpc::download_media_to_file(&store_path, connection_id, params, &target)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?
    } else {
        connector
            .download_media_to_file(&params, &target)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?
    };
    crate::output::emit_download(out, usize::try_from(bytes).unwrap_or(usize::MAX))
}
