use clap::{Args, Subcommand};
use serde_json::{json, Value};
use tracing::debug;
use void_core::db::Database;
use void_core::models::Conversation;
use void_core::remote_changes::{self, unix_now, Applied};
use void_linkedin::connector::invitations::{self, Answer};

use crate::service::writes::RemoteUpdate;

#[derive(Debug, Args)]
pub struct LinkedInArgs {
    #[command(subcommand)]
    pub command: LinkedInCommand,
}

#[derive(Debug, Subcommand)]
pub enum LinkedInCommand {
    /// Invitations to connect you received
    Invitations(InvitationsArgs),
    /// Download media (hidden alias of `void download`)
    #[command(hide = true)]
    Download(DownloadArgs),
}

#[derive(Debug, Args)]
pub struct InvitationsArgs {
    #[command(subcommand)]
    pub command: InvitationsCommand,
}

#[derive(Debug, Subcommand)]
pub enum InvitationsCommand {
    /// Invitations waiting for an answer, as of the last sync
    List(ListInvitationsArgs),
    /// Accept an invitation: its author becomes one of your connections
    Accept(AnswerInvitationArgs),
    /// Ignore an invitation. Its author is not told, but this cannot be undone
    Ignore(AnswerInvitationArgs),
}

#[derive(Debug, Args)]
pub struct ListInvitationsArgs {
    /// LinkedIn connection to use
    #[arg(long)]
    pub connection: Option<String>,
}

#[derive(Debug, Args)]
pub struct AnswerInvitationArgs {
    /// Invitation: its `id` or `invitation_id` in the list, or its message in `void inbox`
    pub id: String,
    /// LinkedIn connection to use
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
    /// LinkedIn connection to use
    #[arg(long)]
    pub connection: Option<String>,
}

pub async fn run(args: &LinkedInArgs) -> anyhow::Result<()> {
    match &args.command {
        LinkedInCommand::Invitations(a) => match &a.command {
            InvitationsCommand::List(a) => list_invitations(a),
            InvitationsCommand::Accept(a) => answer_invitation(a, Answer::Accept).await,
            InvitationsCommand::Ignore(a) => answer_invitation(a, Answer::Ignore).await,
        },
        LinkedInCommand::Download(a) => run_download(a).await,
    }
}

fn list_invitations(args: &ListInvitationsArgs) -> anyhow::Result<()> {
    let db = crate::context::open_db()?;
    let pending = invitations::pending(&db, args.connection.as_deref())?;
    let shown: Vec<_> = pending.iter().map(shown_invitation).collect();
    crate::output::emit(shown)
}

fn shown_invitation(invitation: &Conversation) -> Value {
    let empty = Value::Null;
    let metadata = invitation.metadata.as_ref().unwrap_or(&empty);
    let sent_at = metadata["sent_at"]
        .as_i64()
        .and_then(|at| chrono::DateTime::from_timestamp(at, 0));
    json!({
        "id": invitation.id,
        "connection_id": invitation.connection_id,
        "invitation_id": metadata["invitation_id"],
        "name": invitation.name,
        "headline": metadata["headline"],
        "profile_url": metadata["profile_url"],
        "avatar_url": metadata["avatar_url"],
        "member_id": metadata["member_id"],
        "mutual_connections": metadata["mutual_connections"],
        "note": metadata["note"],
        "sent_at": sent_at.map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
    })
}

/// The invitation to answer that `id` stands for: void's id, the connector's, the
/// one of its message, or LinkedIn's number.
fn find_invitation(
    db: &Database,
    id: &str,
    connection: Option<&str>,
) -> anyhow::Result<Conversation> {
    let wanted = ["-message", "_message"]
        .iter()
        .find_map(|suffix| id.strip_suffix(suffix))
        .unwrap_or(id);
    let mut found = invitations::answerable(db, connection)?;
    found.retain(|c| {
        let number = c.metadata.as_ref().map(|m| &m["invitation_id"]);
        c.id == wanted || c.external_id == wanted || number.is_some_and(|n| n == wanted)
    });
    match found.len() {
        0 => anyhow::bail!(
            "No pending invitation '{id}'. `void linkedin invitations list` shows those of the \
             last sync"
        ),
        1 => Ok(found.remove(0)),
        _ => anyhow::bail!("Several connections have an invitation '{id}': use --connection"),
    }
}

async fn answer_invitation(args: &AnswerInvitationArgs, answer: Answer) -> anyhow::Result<()> {
    use crate::service::{guard, journal};

    let cfg = crate::context::config();
    let agent = guard::AgentContext::detect();
    guard::ensure_agent_may_answer(cfg, &agent, answer)?;

    let db = crate::context::open_db()?;
    let invitation = find_invitation(&db, &args.id, args.connection.as_deref())?;
    let shown = shown_invitation(&invitation);
    let member = shown["member_id"].as_str().unwrap_or_default();
    journal::connection(&invitation.connection_id);
    journal::recipient(member);
    let aliases = [&invitation.id, &invitation.external_id, member];
    let run_id = journal::run_id();
    let author = guard::Recipient::new(aliases);
    guard::check_answer(
        cfg,
        &agent,
        run_id.as_deref(),
        &db,
        answer,
        &invitation.id,
        author,
    )?;

    let connection = cfg
        .find_connection(&invitation.connection_id)
        .filter(|c| c.connector_type.as_str() == void_linkedin::CONNECTOR_ID)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "LinkedIn connection '{}' not found.",
                invitation.connection_id
            )
        })?;
    let secret = invitations::secret(&db, &invitation)?.ok_or_else(|| {
        anyhow::anyhow!("LinkedIn did not give what an answer needs: answer it on linkedin.com")
    })?;
    let store_path = crate::context::store_path();
    let service = if crate::connectors::linkedin::is_browser_mode(&connection.settings) {
        crate::connectors::linkedin::build_native(connection, &store_path, &cfg.sync).changes()
    } else {
        crate::connectors::linkedin::build_linkedin(connection, &cfg.sync)?.changes()
    };
    let change = invitations::answer_change(&invitation, &secret, answer);
    let applied = remote_changes::request(&db, service.as_ref(), &change, &unix_now).await?;
    if let Applied::Refused(error) = applied {
        anyhow::bail!(error);
    }
    let (id, name) = (invitation.id.clone(), invitation.name.clone());
    invitations::end(&db, invitation, Some(answer))?;
    let mut remote = RemoteUpdate::default();
    remote.add(applied);
    if let Some(reason) = remote.waiting_note(&store_path) {
        journal::waiting(reason);
    }
    let mut row = json!({"id": id, "name": name, "answer": answer.as_str()});
    remote.describe(&mut row, &store_path);
    crate::output::emit(row)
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

#[cfg(test)]
mod tests {
    use super::*;
    use void_core::test_fixtures::make_conversation;

    #[test]
    fn an_invitation_is_found_by_any_of_its_ids() {
        let db = Database::open_in_memory().unwrap();
        for (connection, pending) in [("li", true), ("li2", true), ("old", false)] {
            let id = format!("{connection}-invitation-7");
            let external_id = format!("linkedin_{connection}_invitation_7");
            let mut conv = make_conversation(&id, connection, &external_id);
            conv.connector = "linkedin".into();
            conv.metadata = Some(json!({"source": invitations::SOURCE, "pending": pending,
                "invitation_id": "7", "sent_at": 1_750_000_000}));
            db.upsert_conversation(&conv).unwrap();
        }
        let find = |id: &str, connection| find_invitation(&db, id, connection).map(|c| c.id);
        for id in [
            "li-invitation-7",
            "li-invitation-7-message",
            "linkedin_li_invitation_7",
            "linkedin_li_invitation_7_message",
        ] {
            assert_eq!(find(id, None).unwrap(), "li-invitation-7", "{id}");
        }
        assert_eq!(find("7", Some("li2")).unwrap(), "li2-invitation-7");
        let ambiguous = find("7", None).unwrap_err().to_string();
        assert!(ambiguous.contains("--connection"), "{ambiguous}");
        // Answered already.
        assert!(find("old-invitation-7", None).is_err());
    }
}
