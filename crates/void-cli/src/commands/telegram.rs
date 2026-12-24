use std::path::Path;

use clap::{Args, Subcommand};

use void_core::connector::Connector;
use void_telegram::connector::TelegramConnector;
use void_whatsapp::rpc;

use crate::commands::connector_factory::build_telegram_connector;
use crate::service::writes::{via_daemon_or_direct, Daemon};

#[derive(Debug, Args)]
pub struct TelegramArgs {
    #[command(subcommand)]
    pub command: TelegramCommand,
}

#[derive(Debug, Subcommand)]
pub enum TelegramCommand {
    /// Download media (hidden alias of `void download`)
    #[command(hide = true)]
    Download(DownloadArgs),
    /// Forward a message (hidden alias of `void forward`)
    #[command(hide = true)]
    Forward(ForwardArgs),
}

#[derive(Debug, Args)]
pub struct ForwardArgs {
    /// Message ID (void internal ID or external ID)
    pub message_id: String,
    /// Target chat ID, phone number, or username
    #[arg(long)]
    pub to: String,
    /// Not supported by Telegram forwards: refused (send the note separately)
    #[arg(long)]
    pub comment: Option<String>,
    /// Telegram connection to use
    #[arg(long)]
    pub connection: Option<String>,
}

#[derive(Debug, Args)]
pub struct DownloadArgs {
    /// Message ID (void internal ID or external ID)
    pub message_id: String,
    /// Output file path (`-` or `/dev/stdout` for stdout)
    #[arg(long)]
    pub out: String,
    /// Telegram connection to use
    #[arg(long)]
    pub connection: Option<String>,
}

pub async fn run(args: &TelegramArgs) -> anyhow::Result<()> {
    match &args.command {
        TelegramCommand::Download(a) => run_download(a).await,
        TelegramCommand::Forward(a) => run_forward(a).await,
    }
}

/// `void telegram download`: hidden alias of `void download`.
async fn run_download(args: &DownloadArgs) -> anyhow::Result<()> {
    crate::commands::download::run_for("telegram", &args.generic()).await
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

/// Download the media of a Telegram message.
pub(crate) async fn download(
    db: &void_core::db::Database,
    msg: &void_core::models::Message,
    out: &str,
    connection: Option<&str>,
) -> anyhow::Result<()> {
    let cfg = crate::context::config();
    let meta = msg
        .metadata
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("Message has no media metadata."))?;

    let document_id = meta["document_id"]
        .as_i64()
        .or_else(|| meta["photo_id"].as_i64());

    if document_id.is_none() {
        anyhow::bail!("No downloadable media in metadata.");
    }

    let conv = db
        .get_conversation(&msg.conversation_id)?
        .ok_or_else(|| anyhow::anyhow!("Conversation not found: {}", msg.conversation_id))?;
    let connection = connection.unwrap_or(&msg.connection_id);
    let connector = build_telegram_connector(Some(connection), cfg)?;
    let store_path = crate::context::store_path();

    eprintln!("Downloading media from Telegram...");

    let ids = download_ids(&msg.external_id, &conv.external_id, &msg.connection_id)?;
    if void_core::store::is_stdout_path(out) {
        let data = fetch_bytes(&connector, &store_path, ids).await?;
        crate::commands::write_download(out, &data)?;
        return crate::output::emit_download(out, data.len());
    }
    let target = crate::commands::prepare_download_file(out)?;
    let bytes = fetch_to_file(&connector, &store_path, ids, &target).await?;
    crate::output::emit_download(out, usize::try_from(bytes).unwrap_or(usize::MAX))
}

/// Through the daemon's connection when it runs: two processes must not use one
/// session, whose file each of them writes whole.
async fn fetch_bytes(
    connector: &TelegramConnector,
    store_path: &Path,
    (message, chat): (i32, i64),
) -> anyhow::Result<Vec<u8>> {
    let (message, chat) = (&message.to_string(), &chat.to_string());
    via_daemon_or_direct(
        Daemon::with_session(store_path),
        || rpc::download_message(store_path, connector.connection_id(), message, chat),
        || connector.download_media(message, chat),
    )
    .await
}

/// Same, into `target`: the daemon writes the file itself.
async fn fetch_to_file(
    connector: &TelegramConnector,
    store_path: &Path,
    (message, chat): (i32, i64),
    target: &Path,
) -> anyhow::Result<u64> {
    let (message, chat) = (&message.to_string(), &chat.to_string());
    let connection = connector.connection_id();
    via_daemon_or_direct(
        Daemon::with_session(store_path),
        || rpc::download_message_to_file(store_path, connection, message, chat, target),
        || async {
            let data = connector.download_media(message, chat).await?;
            crate::commands::write_download(&target.to_string_lossy(), &data)?;
            Ok(data.len() as u64)
        },
    )
    .await
}

/// Telegram `(message id, chat id)` of a stored message.
///
/// The message external id is `telegram_<connection>_…_<message id>`; the
/// chat id is only in the conversation external id,
/// `telegram_<connection>_<chat id>`. The connection id may contain `_`,
/// and a channel's chat id is negative (`-100…`).
fn download_ids(
    message_external_id: &str,
    conversation_external_id: &str,
    connection_id: &str,
) -> anyhow::Result<(i32, i64)> {
    let message_id = message_external_id
        .rsplit('_')
        .next()
        .and_then(|s| s.parse::<i32>().ok())
        .ok_or_else(|| {
            anyhow::anyhow!("Cannot read a Telegram message id from \"{message_external_id}\"")
        })?;
    let prefix = format!("telegram_{connection_id}_");
    let chat_id = conversation_external_id
        .strip_prefix(&prefix)
        .and_then(|s| s.parse::<i64>().ok())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Cannot read a Telegram chat id from conversation \"{conversation_external_id}\""
            )
        })?;
    Ok((message_id, chat_id))
}

/// `void telegram forward`: hidden alias of `void forward`.
async fn run_forward(args: &ForwardArgs) -> anyhow::Result<()> {
    crate::commands::forward::run_for("telegram", &args.generic()).await
}

impl ForwardArgs {
    /// The `void forward` command this hidden alias stands for.
    pub fn generic(&self) -> crate::commands::forward::ForwardArgs {
        crate::commands::forward::ForwardArgs {
            message_id: self.message_id.clone(),
            to: self.to.clone(),
            comment: self.comment.clone(),
            connection: self.connection.clone(),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// R3-CH-9: a download does not open the session next to the daemon.
    #[tokio::test(start_paused = true)]
    async fn a_download_waits_for_a_daemon_that_restarts() {
        let store = tempfile::tempdir().unwrap();
        let _lock = void_core::sync::FileLock::acquire(&store.path().join("LOCK")).unwrap();
        let connector = TelegramConnector::new("tg", "/nonexistent/tg.json", None, None);
        let out = store.path().join("out");
        let bytes = fetch_bytes(&connector, store.path(), (1, 2)).await;
        let file = fetch_to_file(&connector, store.path(), (1, 2), &out).await;
        for err in [bytes.unwrap_err(), file.unwrap_err()] {
            assert!(format!("{err:#}").contains("did not answer"), "{err:#}");
        }
    }

    #[test]
    fn chat_id_comes_from_the_conversation_not_the_message() {
        assert_eq!(
            download_ids(
                "telegram_telegram_4242",
                "telegram_telegram_-1001234567890",
                "telegram"
            )
            .unwrap(),
            (4242, -1_001_234_567_890)
        );
    }

    #[test]
    fn connection_ids_with_underscores_are_handled() {
        assert_eq!(
            download_ids("telegram_my_tg_99", "telegram_my_tg_777000", "my_tg").unwrap(),
            (99, 777_000)
        );
    }

    #[test]
    fn unparseable_ids_are_errors_not_zero() {
        assert!(download_ids("telegram_tg_x", "telegram_tg_1", "tg").is_err());
        assert!(download_ids("telegram_tg_1", "telegram_other_1", "tg").is_err());
    }
}
