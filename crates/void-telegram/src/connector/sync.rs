use std::sync::Arc;

use grammers_client::client::Client;
use grammers_client::message::Message as TgMessage;
use grammers_client::peer::Peer;
use grammers_client::update::Update;
use grammers_mtsender::UpdatesConfiguration;
use grammers_session::updates::UpdatesLike;
use tokio::sync::mpsc::Receiver;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use void_core::db::Database;
use void_core::models::{Conversation, ConversationKind, Message};
use void_core::progress::BackfillProgress;

use super::extract;
use super::ids;

pub(super) async fn run_sync(
    client: &Client,
    updates: Receiver<UpdatesLike>,
    db: &Arc<Database>,
    connection_id: &str,
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    // Start the live update stream BEFORE backfill so that real-time messages
    // arriving during backfill are not lost. Duplicates are handled by upsert.
    let mut stream = client
        .stream_updates(updates, UpdatesConfiguration { catch_up: true })
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    info!(connection_id, "telegram live update stream started");

    let backfill_task = async {
        if let Err(e) = backfill_dialogs(client, db, connection_id).await {
            warn!(connection_id, error = %e, "telegram backfill failed");
        }
        void_core::status!("[telegram:{connection_id}] listening for new messages");
    };

    let updates_task = async {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    info!(connection_id, "telegram sync cancelled, persisting update state");
                    let _ = stream.sync_update_state().await;
                    break;
                }
                update = stream.next() => {
                    match update {
                        Ok(update) => {
                            if let Err(e) = handle_update(client, db, connection_id, &update).await {
                                warn!(error = %e, "error handling telegram update");
                            }
                        }
                        Err(e) => {
                            warn!(error = %e, "telegram update stream error");
                        }
                    }
                    let _ = stream.sync_update_state().await;
                }
            }
        }
    };

    tokio::join!(backfill_task, updates_task);
    Ok(())
}

async fn backfill_dialogs(
    client: &Client,
    db: &Arc<Database>,
    connection_id: &str,
) -> anyhow::Result<()> {
    info!(connection_id, "starting telegram dialog backfill");
    let mut progress = BackfillProgress::new("telegram", "dialogs");

    let mut dialogs = client.iter_dialogs();

    while let Some(dialog) = dialogs.next().await? {
        let peer = dialog.peer();
        let chat_id = peer.id().to_string();
        let conv_external_id = ids::conversation_external_id(connection_id, &chat_id);

        let kind = conversation_kind(peer);

        let conv = Conversation {
            id: ids::conversation_row_id(connection_id, &chat_id),
            connection_id: connection_id.to_string(),
            connector: "telegram".to_string(),
            external_id: conv_external_id.clone(),
            name: peer.name().map(|n| n.to_string()),
            kind,
            last_message_at: None,
            unread_count: 0,
            is_muted: false,
            metadata: None,
        };
        db.upsert_conversation(&conv)?;

        backfill_messages(client, db, connection_id, peer, &chat_id, &conv.id).await?;

        progress.inc(1);
    }

    progress.finish();
    info!(
        connection_id,
        dialogs = progress.items,
        "telegram backfill complete"
    );
    Ok(())
}

async fn backfill_messages(
    client: &Client,
    db: &Arc<Database>,
    connection_id: &str,
    peer: &Peer,
    chat_id: &str,
    conv_id: &str,
) -> anyhow::Result<()> {
    let peer_ref = peer
        .to_ref()
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .ok_or_else(|| anyhow::anyhow!("could not resolve peer ref for backfill"))?;
    let mut messages = client.iter_messages(peer_ref).limit(100);

    while let Some(msg) = messages.next().await? {
        let external_id = ids::message_external_id(connection_id, chat_id, msg.id());

        if db.message_exists(connection_id, &external_id)? {
            break;
        }

        let void_msg = tg_message_to_void(&msg, connection_id, chat_id, conv_id);
        db.upsert_message(&void_msg)?;
    }

    Ok(())
}

async fn handle_update(
    client: &Client,
    db: &Arc<Database>,
    connection_id: &str,
    update: &Update,
) -> anyhow::Result<()> {
    match update {
        Update::NewMessage(msg) => {
            handle_new_message(client, db, connection_id, msg).await?;
        }
        Update::MessageEdited(msg) => {
            handle_new_message(client, db, connection_id, msg).await?;
        }
        Update::MessageDeleted(deletion) => {
            for msg_id in deletion.messages() {
                debug!(msg_id, channel_id = ?deletion.channel_id(), "telegram message deleted (no-op in DB)");
            }
        }
        _ => {}
    }
    Ok(())
}

async fn handle_new_message(
    _client: &Client,
    db: &Arc<Database>,
    connection_id: &str,
    msg: &TgMessage,
) -> anyhow::Result<()> {
    let peer = match msg.peer() {
        Some(p) => p,
        None => return Ok(()),
    };

    let chat_id = peer.id().to_string();
    let conv_external_id = ids::conversation_external_id(connection_id, &chat_id);
    let conv_name = peer.name().unwrap_or("?").to_string();

    let kind = conversation_kind(peer);

    let conv_id = ids::conversation_row_id(connection_id, &chat_id);
    let conv = Conversation {
        id: conv_id.clone(),
        connection_id: connection_id.to_string(),
        connector: "telegram".to_string(),
        external_id: conv_external_id.clone(),
        name: Some(conv_name.clone()),
        kind,
        last_message_at: Some(msg.date().as_second()),
        unread_count: if msg.outgoing() { 0 } else { 1 },
        is_muted: false,
        metadata: None,
    };
    db.upsert_conversation(&conv)?;

    let void_msg = tg_message_to_void(msg, connection_id, &chat_id, &conv_id);
    db.upsert_message(&void_msg)?;

    let sender_name = msg
        .sender()
        .and_then(|s| s.name().map(|n| n.to_string()))
        .unwrap_or_else(|| "unknown".to_string());
    let preview: String = extract::extract_text(msg)
        .unwrap_or_default()
        .chars()
        .take(80)
        .collect();
    let time = chrono::DateTime::from_timestamp(msg.date().as_second(), 0)
        .unwrap_or_default()
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d %H:%M:%S %Z")
        .to_string();
    let direction = if msg.outgoing() { "sent" } else { "new" };
    void_core::status!(
        "[telegram:{connection_id}] {time} ({direction}) {conv_name} — {sender_name}: {preview}"
    );

    Ok(())
}

/// Telegram communities group several chats under one umbrella; they hold
/// conversations like a group does, so they are stored as groups.
fn conversation_kind(peer: &Peer) -> ConversationKind {
    match peer {
        Peer::User(_) => ConversationKind::Dm,
        Peer::Group(_) | Peer::Community(_) => ConversationKind::Group,
        Peer::Channel(_) => ConversationKind::Channel,
    }
}

/// The parts of a Telegram message that end up in the database, read once
/// from the grammers type so the mapping can be tested without a client.
#[derive(Debug, Clone, Default)]
pub(crate) struct TgMessageFields {
    pub id: i32,
    pub date: i64,
    pub sender_id: Option<String>,
    pub sender_name: Option<String>,
    pub reply_to: Option<i32>,
    pub text: Option<String>,
    pub media_type: Option<String>,
    pub metadata: Option<serde_json::Value>,
}

impl TgMessageFields {
    pub(crate) fn from_message(msg: &TgMessage) -> Self {
        Self {
            id: msg.id(),
            date: msg.date().as_second(),
            sender_id: msg.sender().map(|s| s.id().to_string()),
            sender_name: msg.sender().and_then(|s| s.name().map(|n| n.to_string())),
            reply_to: msg.reply_to_message_id(),
            text: extract::extract_text(msg),
            media_type: extract::extract_media_type(msg),
            metadata: extract::extract_media_metadata(msg),
        }
    }
}

fn tg_message_to_void(
    msg: &TgMessage,
    connection_id: &str,
    chat_id: &str,
    conv_id: &str,
) -> Message {
    build_void_message(
        &TgMessageFields::from_message(msg),
        connection_id,
        chat_id,
        conv_id,
    )
}

/// Map a Telegram message of chat `chat_id` to a stored message. The chat id
/// is part of the identity: message ids are only unique inside one chat.
pub(crate) fn build_void_message(
    f: &TgMessageFields,
    connection_id: &str,
    chat_id: &str,
    conv_id: &str,
) -> Message {
    Message {
        id: ids::message_row_id(connection_id, chat_id, f.id),
        conversation_id: conv_id.to_string(),
        connection_id: connection_id.to_string(),
        connector: "telegram".to_string(),
        external_id: ids::message_external_id(connection_id, chat_id, f.id),
        sender: f.sender_id.clone().unwrap_or_else(|| "unknown".to_string()),
        sender_name: f.sender_name.clone(),
        sender_avatar_url: None,
        body: f.text.clone(),
        timestamp: f.date,
        synced_at: Some(chrono::Utc::now().timestamp()),
        is_archived: false,
        is_saved: false,
        reply_to_id: f
            .reply_to
            .map(|id| ids::message_external_id(connection_id, chat_id, id)),
        media_type: f.media_type.clone(),
        metadata: f.metadata.clone(),
        context_id: Some(ids::conversation_external_id(connection_id, chat_id)),
        context: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// TG-01 / DB-03: two chats with the same message id are two rows, and
    /// both inserts are reported as new (so both fire hooks).
    #[test]
    fn same_message_id_in_two_chats_is_two_messages() {
        let db = Database::open_in_memory().unwrap();
        for chat in ["-100111", "-100222"] {
            db.upsert_conversation(&Conversation {
                id: ids::conversation_row_id("tg", chat),
                connection_id: "tg".into(),
                connector: "telegram".into(),
                external_id: ids::conversation_external_id("tg", chat),
                name: None,
                kind: ConversationKind::Group,
                last_message_at: None,
                unread_count: 0,
                is_muted: false,
                metadata: None,
            })
            .unwrap();
        }
        let a = TgMessageFields {
            id: 5000,
            text: Some("in A".into()),
            ..Default::default()
        };
        let b = TgMessageFields {
            id: 5000,
            text: Some("in B".into()),
            ..Default::default()
        };
        let ma = build_void_message(&a, "tg", "-100111", "tg--100111");
        let mb = build_void_message(&b, "tg", "-100222", "tg--100222");
        assert!(db.upsert_message(&ma).unwrap());
        assert!(db.upsert_message(&mb).unwrap());
        assert_eq!(
            db.get_message(&ma.id).unwrap().unwrap().body.as_deref(),
            Some("in A")
        );
        assert_eq!(
            db.get_message(&mb.id).unwrap().unwrap().body.as_deref(),
            Some("in B")
        );
    }
}
