use std::path::Path;

use clap::{Args, Subcommand};
use void_core::connector::Connector;
use void_whatsapp::connector::WhatsAppConnector;
use void_whatsapp::rpc::{self, RpcDownloadParams};

use crate::commands::connector_factory::build_whatsapp_connector_for_cli;
use crate::service::writes::{via_daemon_or_direct, Daemon};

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

    eprintln!(
        "Downloading {} ({} bytes) from WhatsApp...",
        media_type, file_length
    );

    let params = RpcDownloadParams {
        direct_path: direct_path.to_string(),
        media_key: media_key.to_string(),
        file_sha256: file_sha256.to_string(),
        file_enc_sha256: file_enc_sha256.to_string(),
        file_length,
        media_type: media_type.to_string(),
    };

    if void_core::store::is_stdout_path(out) {
        // Bytes path: only stdout needs the media in memory.
        let data = fetch_bytes(&connector, &store_path, &params).await?;
        crate::commands::write_download(out, &data)?;
        return crate::output::emit_download(out, data.len());
    }

    // A file: the media is streamed to disk (through a 0600 part file)
    // instead of being held in memory, base64-encoded by the daemon.
    let target = crate::commands::prepare_download_file(out)?;
    let bytes = fetch_to_file(&connector, &store_path, &params, &target).await?;
    crate::output::emit_download(out, usize::try_from(bytes).unwrap_or(usize::MAX))
}

async fn fetch_bytes(
    connector: &WhatsAppConnector,
    store_path: &Path,
    params: &RpcDownloadParams,
) -> anyhow::Result<Vec<u8>> {
    via_daemon_or_direct(
        Daemon::with_session(store_path),
        || rpc::download_media(store_path, connector.connection_id(), params.clone()),
        || async {
            Ok(connector
                .download_media(
                    &params.direct_path,
                    &params.media_key,
                    &params.file_sha256,
                    &params.file_enc_sha256,
                    params.file_length,
                    &params.media_type,
                )
                .await?)
        },
    )
    .await
}

async fn fetch_to_file(
    connector: &WhatsAppConnector,
    store_path: &Path,
    params: &RpcDownloadParams,
    target: &Path,
) -> anyhow::Result<u64> {
    via_daemon_or_direct(
        Daemon::with_session(store_path),
        || {
            rpc::download_media_to_file(
                store_path,
                connector.connection_id(),
                params.clone(),
                target,
            )
        },
        || async { Ok(connector.download_media_to_file(params, target).await?) },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// R2-CH-9: the endpoint is missing while the daemon restarts its
    /// connections: a download waits for it, as a send does.
    #[tokio::test(start_paused = true)]
    async fn a_download_waits_for_a_daemon_that_restarts() {
        let store = tempfile::tempdir().unwrap();
        let _lock = void_core::sync::FileLock::acquire(&store.path().join("LOCK")).unwrap();
        let connector = WhatsAppConnector::new("wa", "/nonexistent/wa.db");
        let params = RpcDownloadParams {
            direct_path: "/v/1".into(),
            media_key: String::new(),
            file_sha256: String::new(),
            file_enc_sha256: String::new(),
            file_length: 1,
            media_type: "image".into(),
        };
        let out = store.path().join("out");
        let bytes = fetch_bytes(&connector, store.path(), &params).await;
        let file = fetch_to_file(&connector, store.path(), &params, &out).await;
        for err in [bytes.unwrap_err(), file.unwrap_err()] {
            assert!(format!("{err:#}").contains("did not answer"), "{err:#}");
        }
    }
}
