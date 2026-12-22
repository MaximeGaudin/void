use clap::{Args, Subcommand};
use void_core::connector::Connector;

use crate::commands::connector_factory::build_telegram_connector;

#[derive(Debug, Args)]
pub struct TelegramArgs {
    #[command(subcommand)]
    pub command: TelegramCommand,
}

#[derive(Debug, Subcommand)]
pub enum TelegramCommand {
    /// Download media from a Telegram message
    Download(DownloadArgs),
    /// Forward a message to another chat
    Forward(ForwardArgs),
}

#[derive(Debug, Args)]
pub struct ForwardArgs {
    /// Message ID (void internal ID or external ID)
    pub message_id: String,
    /// Target chat ID, phone number, or username
    #[arg(long)]
    pub to: String,
    /// Optional comment (note: currently ignored by Telegram forwarding)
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

async fn run_download(args: &DownloadArgs) -> anyhow::Result<()> {
    let cfg = crate::context::void_config();

    let db = crate::context::open_db()?;

    let msg = super::resolve::resolve_message(&db, &args.message_id)?;

    if msg.connector != "telegram" {
        anyhow::bail!(
            "Message {} is from connector '{}', not telegram.",
            args.message_id,
            msg.connector
        );
    }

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
    let (raw_msg_id, raw_chat_id) =
        download_ids(&msg.external_id, &conv.external_id, &msg.connection_id)?;

    let conn_id =
        super::resolve::resolve_forward_connection(args.connection.as_deref(), &msg.connection_id);
    let connector = build_telegram_connector(Some(conn_id), cfg)?;

    eprintln!("Downloading media from Telegram...");

    let data = connector.download_media(raw_msg_id, raw_chat_id).await?;

    crate::commands::write_download(&args.out, &data)?;
    crate::output::emit_download(&args.out, data.len())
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

async fn run_forward(args: &ForwardArgs) -> anyhow::Result<()> {
    let cfg = crate::context::void_config();
    crate::service::guard::check_outbound_lists(cfg, "telegram forward", &[Some(&args.to)])?;

    let db = crate::context::open_db()?;

    let msg = super::resolve::resolve_message(&db, &args.message_id)?;

    super::resolve::check_forward_connector(&args.message_id, &msg.connector, "telegram")?;

    let conv = db
        .get_conversation(&msg.conversation_id)?
        .ok_or_else(|| anyhow::anyhow!("Conversation not found: {}", msg.conversation_id))?;

    let conn_id =
        super::resolve::resolve_forward_connection(args.connection.as_deref(), &msg.connection_id);
    let connector = build_telegram_connector(Some(conn_id), cfg)?;

    let fwd_id = connector
        .forward(
            &msg.external_id,
            &conv.external_id,
            &args.to,
            void_core::connector::ForwardOptions::with_comment(args.comment.as_deref()),
        )
        .await?;

    eprintln!("Message forwarded (id: {fwd_id})");
    crate::output::emit(crate::output::outbound_data(&fwd_id, None))
}

#[cfg(test)]
mod tests {
    use super::download_ids;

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
