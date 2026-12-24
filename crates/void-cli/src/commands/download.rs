//! `void download <message-id>`: save a message's media or attachments,
//! whatever connector the message comes from.

use clap::Args;
use void_core::db::Database;
use void_core::models::Message;

/// Format `--convert` turns pictures into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ConvertFormat {
    Jpeg,
}

#[derive(Debug, Default, Args)]
pub struct DownloadArgs {
    /// Message ID (void ID, external ID, or Slack link)
    pub message_id: String,
    /// Output file (`-` for stdout); a directory when the message has
    /// several files and no --index is given
    #[arg(long)]
    pub out: String,
    /// Download only the file at this index (0-based), for messages with
    /// several files (Slack, Gmail, iMessage, LinkedIn)
    #[arg(long, alias = "file-index")]
    pub index: Option<usize>,
    /// Connection to use (default: the message's own connection)
    #[arg(long)]
    pub connection: Option<String>,
    /// Convert HEIC pictures, which most browsers cannot display; other
    /// files are saved unchanged (iMessage only)
    #[arg(long, value_enum)]
    pub convert: Option<ConvertFormat>,
}

/// The message `id`, checked to come from `connector`.
pub(crate) fn message_for(db: &Database, id: &str, connector: &str) -> anyhow::Result<Message> {
    let msg = super::resolve::resolve_message(db, id)?;
    super::resolve::check_forward_connector(id, &msg.connector, connector)?;
    Ok(msg)
}

/// The connector-specific spellings (`void slack|whatsapp|telegram|linkedin
/// download`, hidden aliases): `void download`, for a message of `connector`.
pub(crate) async fn run_for(connector: &str, args: &DownloadArgs) -> anyhow::Result<()> {
    let db = crate::context::open_db()?;
    message_for(&db, &args.message_id, connector)?;
    run(args).await
}

pub async fn run(args: &DownloadArgs) -> anyhow::Result<()> {
    let db = crate::context::open_db()?;
    let msg = super::resolve::resolve_message(&db, &args.message_id)?;
    let out = args.out.as_str();
    let connection = args.connection.as_deref();
    let single = |what: &str| -> anyhow::Result<()> {
        if args.index.is_some_and(|i| i > 0) {
            anyhow::bail!("{what} messages carry a single media file: --index must be 0");
        }
        Ok(())
    };
    if args.convert.is_some() && msg.connector != void_imessage::CONNECTOR_ID {
        anyhow::bail!("--convert is only available for iMessage attachments");
    }
    match msg.connector.as_str() {
        "slack" => super::slack::download(&msg, out, args.index, connection).await,
        "gmail" => download_gmail(&msg, out, args.index, connection).await,
        "whatsapp" => {
            single("WhatsApp")?;
            super::whatsapp::download(&msg, out, connection).await
        }
        "telegram" => {
            single("Telegram")?;
            super::telegram::download(&db, &msg, out, connection).await
        }
        "linkedin" => super::linkedin::download(&msg, out, args.index, connection).await,
        void_imessage::CONNECTOR_ID => download_imessage(&msg, args).await,
        other => anyhow::bail!("Messages from {other} have no downloadable media"),
    }
}

/// Write each `(name, bytes)` as `<dir>/<i>_<safe name>`; report every file.
/// The command fails when one of them could not be downloaded.
pub(crate) fn save_numbered(
    dir: &str,
    files: Vec<(String, anyhow::Result<Vec<u8>>)>,
) -> anyhow::Result<()> {
    if void_core::store::is_stdout_path(dir) {
        anyhow::bail!(
            "the message has {} files: pass --index N to write one to stdout, or a directory",
            files.len()
        );
    }
    if void_core::store::is_staged_download(dir) {
        // For a client of this store, which pulls back one file. Without this
        // its user reads that files were saved, in a folder of this machine.
        anyhow::bail!(
            "in remote store mode a message with several files is downloaded one file at a \
             time: pass --index N, from 0 to {}",
            files.len().saturating_sub(1)
        );
    }
    // Before the directory is created, which an agent may not do anywhere.
    crate::service::guard::check_download_target(dir)?;
    std::fs::create_dir_all(dir)?;
    let mut saved = Vec::new();
    for (i, (name, data)) in files.into_iter().enumerate() {
        match data {
            Ok(data) => {
                let dest = super::numbered_download_path(dir, i, &name)?;
                super::write_download(dest.to_string_lossy().as_ref(), &data)?;
                eprintln!("Saved to {} ({} bytes).", dest.display(), data.len());
                saved.push(serde_json::json!({ "path": dest, "bytes": data.len() }));
            }
            Err(e) => {
                eprintln!("Skipping file {i} ({name}): {e}");
                saved.push(serde_json::json!({ "index": i, "name": name, "error": e.to_string() }));
            }
        }
    }
    crate::output::emit_envelope(&crate::service::writes::batch_envelope(saved))
}

/// Gmail attachments listed in the message metadata (`filename`,
/// `attachment_id`).
async fn download_gmail(
    msg: &Message,
    out: &str,
    index: Option<usize>,
    connection: Option<&str>,
) -> anyhow::Result<()> {
    let attachments: Vec<(String, String)> = msg
        .metadata
        .as_ref()
        .and_then(|m| m.get("attachments"))
        .and_then(|a| a.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|att| {
                    let id = att.get("attachment_id")?.as_str()?;
                    let name = att
                        .get("filename")
                        .and_then(|v| v.as_str())
                        .unwrap_or("attachment");
                    Some((name.to_string(), id.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    if attachments.is_empty() {
        anyhow::bail!("Message has no attachments.");
    }
    let connector = super::connector_factory::build_gmail_connector(Some(
        connection.unwrap_or(&msg.connection_id),
    ))?;
    let fetch = |id: String| {
        let connector = &connector;
        async move {
            connector
                .get_attachment_data(&msg.external_id, &id)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))
        }
    };
    let chosen = match index {
        Some(i) => Some(attachments.get(i).cloned().ok_or_else(|| {
            anyhow::anyhow!(
                "No attachment at index {i} (message has {}).",
                attachments.len()
            )
        })?),
        None if attachments.len() == 1 => attachments.first().cloned(),
        None => None,
    };
    if let Some((_, id)) = chosen {
        let data = fetch(id).await?;
        super::write_download(out, &data)?;
        return crate::output::emit_download(out, data.len());
    }
    let mut files = Vec::new();
    for (name, id) in attachments {
        files.push((name, fetch(id).await));
    }
    save_numbered(out, files)
}

/// Files of an iMessage message, read from the Messages attachments folder.
async fn download_imessage(msg: &Message, args: &DownloadArgs) -> anyhow::Result<()> {
    let connector = super::connector_factory::build_imessage_connector(
        args.connection.as_deref().unwrap_or(&msg.connection_id),
    )?;
    let mut files = connector
        .download(msg, args.index, args.convert.is_some())
        .await?;
    if files.len() > 1 {
        return save_numbered(&args.out, files);
    }
    let (_, data) = files
        .pop()
        .ok_or_else(|| anyhow::anyhow!("Message has no attachments."))?;
    let data = data?;
    super::write_download(&args.out, &data)?;
    crate::output::emit_download(&args.out, data.len())
}

#[cfg(test)]
mod tests {
    use super::{message_for, save_numbered};
    use void_core::db::Database;
    use void_core::test_fixtures::{make_conversation_named, make_message};

    #[test]
    fn a_file_that_fails_fails_the_command_and_the_others_are_saved() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let out = out.to_str().unwrap();
        let good = || ("a.txt".to_string(), Ok(b"x".to_vec()));
        save_numbered(out, vec![good(), good()]).unwrap();
        let failed = ("b.txt".to_string(), Err(anyhow::anyhow!("expired")));
        let err = save_numbered(out, vec![failed, good()]).unwrap_err();
        assert_eq!(err.to_string(), "1 of 2 item(s) failed");
        assert!(std::path::Path::new(out).join("1_a.txt").exists());
    }

    #[test]
    fn several_files_do_not_fit_stdout() {
        for out in ["-", "/dev/stdout"] {
            let err = save_numbered(out, Vec::new()).unwrap_err().to_string();
            assert!(err.contains("--index"), "{err}");
        }
        assert!(!std::path::Path::new("-").exists());
    }

    /// A client of a remote store pulls back one file: say so before any other
    /// file is reported as saved.
    #[test]
    fn several_files_are_refused_to_a_remote_client() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("staging");
        // As the client writes it, with `/` on every system.
        let root = dir.path().display();
        let out = format!("{root}/staging/0b9a3c1e-7f0e-4d8e-9a53-2f1f6f0f7c11-photos");
        let file = || ("a.txt".to_string(), Ok(b"x".to_vec()));
        let result = save_numbered(&out, vec![file(), file()]);
        let error = result.unwrap_err().to_string();
        assert!(error.contains("--index N, from 0 to 1"), "{error}");
        assert!(!staging.exists());
    }

    #[test]
    fn message_for_checks_the_connector() {
        let db = Database::open_in_memory().unwrap();
        let conv = make_conversation_named(
            "c1",
            "C1",
            "general",
            void_core::models::ConversationKind::Channel,
        );
        db.upsert_conversation(&conv).unwrap();
        let mut msg = make_message("m1", "c1", "test-slack", "hi", 1_700_000_000);
        msg.connector = "slack".into();
        db.upsert_message(&msg).unwrap();
        assert_eq!(message_for(&db, "m1", "slack").unwrap().id, "m1");
        let err = message_for(&db, "m1", "telegram").unwrap_err().to_string();
        assert!(err.contains("not telegram"), "{err}");
    }
}
