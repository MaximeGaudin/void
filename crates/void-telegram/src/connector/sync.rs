use std::sync::Arc;

use grammers_client::client::Client;
use grammers_client::message::Message as TgMessage;
use grammers_client::peer::Peer;
use grammers_client::update::Update;
use grammers_mtsender::UpdatesConfiguration;
use grammers_session::types::{PeerId, PeerKind};
use grammers_session::updates::UpdatesLike;
use grammers_tl_types as tl;
use tokio::sync::mpsc::Receiver;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use void_core::db::Database;
use void_core::models::{Conversation, ConversationKind, Message};

use super::extract;
use super::ids;
use super::people::{self, People};

pub(super) async fn run_sync(
    client: &Client,
    updates: Receiver<UpdatesLike>,
    db: &Arc<Database>,
    connection_id: &str,
    history_cutoff: Option<i64>,
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    // Start the live update stream BEFORE backfill so that real-time messages
    // arriving during backfill are not lost. Duplicates are handled by upsert.
    let opening = client.stream_updates(updates, UpdatesConfiguration { catch_up: true });
    let Some(stream) = cancel.run_until_cancelled(opening).await else {
        return Ok(());
    };
    let mut stream = stream.map_err(|e| anyhow::anyhow!("{e}"))?;

    info!(connection_id, "telegram live update stream started");

    let backfill_task = async {
        let mut source = super::backfill::ClientHistory { client };
        // History is not news: the backfill fires no `new_message` hooks.
        match void_core::hooks::without_hooks(super::backfill::backfill_dialogs(
            &mut source,
            db,
            connection_id,
            history_cutoff,
        ))
        .await
        {
            Ok(0) => {}
            Ok(failed) => {
                warn!(
                    connection_id,
                    failed, "telegram backfill incomplete, will retry on next start"
                )
            }
            Err(e) => warn!(connection_id, error = %e, "telegram backfill failed"),
        }
        super::avatars::refresh_dialogs(client, db, connection_id).await;
        void_core::status!("[telegram:{connection_id}] listening for new messages");
    };

    let avatars = super::avatars::Refresher::default();
    let avatars = &avatars;
    let people = &People::default();
    let gaps = super::gaps::GapWatch::start(db, connection_id, chrono::Utc::now().timestamp());
    let gaps = &gaps;
    let updates_task = super::update_loop::run_update_loop(
        &mut stream,
        |update: Arc<Update>| async move {
            handle_update(client, db, connection_id, avatars, people, &update).await?;
            gaps.seen(chrono::Utc::now().timestamp());
            Ok(())
        },
        cancel,
        super::update_loop::Backoff::default(),
        super::update_loop::STATE_FLUSH_INTERVAL,
    );

    // The backfill runs alongside the live stream; a fatal stream error ends
    // the sync right away instead of waiting for the backfill.
    let mut history = super::backfill::ClientHistory { client };
    let gaps_task = gaps.fill(&mut history, history_cutoff);
    tokio::pin!(gaps_task);
    tokio::pin!(backfill_task);
    tokio::pin!(updates_task);
    let mut backfill_running = true;
    loop {
        tokio::select! {
            _ = &mut backfill_task, if backfill_running => backfill_running = false,
            () = &mut gaps_task => {}
            result = &mut updates_task => return result,
        }
    }
}

async fn handle_update(
    client: &Client,
    db: &Arc<Database>,
    connection_id: &str,
    avatars: &super::avatars::Refresher,
    people: &People,
    update: &Update,
) -> anyhow::Result<()> {
    match update {
        Update::NewMessage(msg) => {
            handle_new_message(client, db, connection_id, avatars, people, msg, false).await?;
        }
        Update::MessageEdited(msg) => {
            handle_new_message(client, db, connection_id, avatars, people, msg, true).await?;
        }
        Update::MessageDeleted(deletion) => {
            let removed = apply_deletion(
                db,
                connection_id,
                deletion.channel_id(),
                deletion.messages(),
            )?;
            debug!(removed, channel_id = ?deletion.channel_id(), "telegram messages deleted");
        }
        Update::Raw(raw) => {
            if let tl::enums::Update::MessageReactions(reactions) = &raw.raw {
                super::reactions::apply_update(db, connection_id, reactions)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Remove deleted messages. A channel/supergroup deletion names its chat; a
/// deletion elsewhere carries only ids from the account-wide counter shared
/// by private chats and basic groups, so it is looked up in those chats.
/// Returns the number of rows removed.
pub(crate) fn apply_deletion(
    db: &Database,
    connection_id: &str,
    channel_id: Option<i64>,
    msg_ids: &[i32],
) -> anyhow::Result<usize> {
    let chats: Vec<String> = match channel_id {
        Some(id) => vec![PeerId::channel_unchecked(id).to_string()],
        None => {
            let prefix = format!("telegram_{connection_id}_");
            db.list_conversations(Some(connection_id), Some("telegram"), i64::MAX, true)?
                .into_iter()
                .filter_map(|c| c.external_id.strip_prefix(&prefix).map(str::to_string))
                .filter(|chat| !is_channel_chat_id(chat))
                .collect()
        }
    };
    let mut removed = 0;
    for msg_id in msg_ids {
        for chat in &chats {
            let external_id = ids::message_external_id(connection_id, chat, *msg_id);
            if db.delete_message_by_external_id(connection_id, &external_id)? {
                removed += 1;
                break;
            }
        }
    }
    Ok(removed)
}

/// Channels and supergroups have Bot API ids below -1000000000000. The id of
/// a basic group can start with `-100` too.
fn is_channel_chat_id(chat_id: &str) -> bool {
    chat_id
        .parse()
        .ok()
        .and_then(PeerId::from_bot_api_dialog_id)
        .is_some_and(|id| id.kind() == PeerKind::Channel)
}

/// The conversation row for a live message. Only a new message moves
/// `last_message_at` and the unread count (an edit of an old message does
/// not); an unknown name keeps the stored one.
#[allow(clippy::too_many_arguments)]
pub(crate) fn live_conversation(
    existing: Option<&Conversation>,
    connection_id: &str,
    chat_id: &str,
    name: Option<&str>,
    kind: ConversationKind,
    date: i64,
    outgoing: bool,
    edited: bool,
) -> Conversation {
    let stored_unread = existing.map(|c| c.unread_count).unwrap_or(0);
    let unread_count = match (edited, outgoing) {
        (true, _) => stored_unread,
        // Replying means the chat was read.
        (false, true) => 0,
        (false, false) => stored_unread + 1,
    };
    let stored_last = existing.and_then(|c| c.last_message_at);
    let last_message_at = if edited {
        stored_last
    } else {
        Some(stored_last.map_or(date, |t| t.max(date)))
    };
    Conversation {
        id: ids::conversation_row_id(connection_id, chat_id),
        connection_id: connection_id.to_string(),
        connector: "telegram".to_string(),
        external_id: ids::conversation_external_id(connection_id, chat_id),
        name: name
            .map(str::to_string)
            .or_else(|| existing.and_then(|c| c.name.clone())),
        kind,
        last_message_at,
        unread_count,
        is_muted: existing.is_some_and(|c| c.is_muted),
        metadata: existing.and_then(|c| c.metadata.clone()),
    }
}

/// The chat of a live message.
pub(crate) struct LiveChat<'a> {
    pub id: String,
    pub name: Option<&'a str>,
    pub kind: ConversationKind,
}

/// Store a live message and its conversation. `None` for the edit of a message
/// that is not stored (past retention, older than the backfill): it must not
/// come back as a new one.
pub(crate) fn store_live(
    db: &Database,
    connection_id: &str,
    chat: &LiveChat<'_>,
    fields: &TgMessageFields,
    edited: bool,
) -> anyhow::Result<Option<Message>> {
    let external_id = ids::message_external_id(connection_id, &chat.id, fields.id);
    if edited && !db.message_exists(connection_id, &external_id)? {
        debug!(external_id, "edit of a message that is not stored");
        return Ok(None);
    }
    let conv_id = ids::conversation_row_id(connection_id, &chat.id);
    let write_conversation = |counted: bool| -> anyhow::Result<()> {
        let existing = db.get_conversation(&conv_id)?;
        let conv = live_conversation(
            existing.as_ref(),
            connection_id,
            &chat.id,
            chat.name,
            chat.kind,
            fields.date,
            fields.outgoing,
            !counted,
        );
        Ok(db.upsert_conversation(&conv)?)
    };
    write_conversation(false)?;
    let mut message = build_void_message(fields, connection_id, &chat.id, &conv_id);
    message.sender_avatar_url = super::avatars::cached_url(db, connection_id, &message.sender);
    // Telegram repeats the last updates after a restart, and a failed one is
    // tried again: count a message once.
    if db.upsert_message(&message)? {
        write_conversation(true)?;
    }
    Ok(Some(message))
}

#[allow(clippy::too_many_arguments)]
async fn handle_new_message(
    client: &Client,
    db: &Arc<Database>,
    connection_id: &str,
    avatars: &super::avatars::Refresher,
    people: &People,
    msg: &TgMessage,
    edited: bool,
) -> anyhow::Result<()> {
    let msg = &people.with_chat(client, msg).await?;
    let Some(chat_id) = people::chat_of(&msg.raw) else {
        return Ok(());
    };
    let conv_id = ids::conversation_row_id(connection_id, &chat_id.to_string());
    let existing = db.get_conversation(&conv_id)?;
    // Short updates do not describe the chat nor the sender.
    let peer = match msg.peer() {
        Some(peer) => Some(peer.clone()),
        // Without a name, Telegram did not answer the last time.
        None if existing.as_ref().is_some_and(|c| c.name.is_some()) => None,
        None => people.find(client, chat_id, msg.peer_ref()).await,
    };
    let mut fields = TgMessageFields::from_message(msg);
    let mut sender = msg.sender().cloned();
    if let (None, Some(id)) = (&sender, people::sender_of(&msg.raw)) {
        if id == PeerId::self_user() {
            sender = people.me(client).await.ok().cloned();
        } else if id == chat_id {
            sender = peer.clone();
            fields.sender_name = existing.as_ref().and_then(|c| c.name.clone());
        } else {
            sender = people.find(client, id, msg.sender_ref()).await;
        }
        fields.sender_id = match &sender {
            Some(sender) => Some(sender.id().to_string()),
            None => (id != PeerId::self_user()).then(|| id.to_string()),
        };
        if let Some(name) = sender.as_ref().and_then(|s| s.name()) {
            fields.sender_name = Some(name.to_string());
        }
    }
    let chat = LiveChat {
        id: chat_id.to_string(),
        name: peer.as_ref().and_then(|p| p.name()),
        kind: match (&peer, &existing) {
            (Some(peer), _) => conversation_kind(peer),
            (None, Some(existing)) => existing.kind,
            (None, None) => people::kind_of(chat_id, &msg.raw),
        },
    };
    let Some(void_msg) = store_live(db, connection_id, &chat, &fields, edited)? else {
        return Ok(());
    };
    for peer in peer
        .iter()
        .chain(sender.iter().filter(|s| s.id() != chat_id))
    {
        avatars.spawn(client, db, connection_id, peer);
    }

    // Message text stays out of the daemon log (a plain file in the store)
    // unless debug logging is on.
    let preview: String = void_msg
        .body
        .iter()
        .flat_map(|b| b.chars())
        .take(80)
        .collect();
    debug!(
        connection_id,
        timestamp = void_msg.timestamp,
        conversation = void_msg.conversation_id,
        sender = void_msg.sender_name.as_deref().unwrap_or("unknown"),
        edited,
        outgoing = msg.outgoing(),
        preview,
        "stored Telegram message"
    );

    Ok(())
}

/// Telegram communities group several chats under one umbrella; they hold
/// conversations like a group does, so they are stored as groups.
pub(crate) fn conversation_kind(peer: &Peer) -> ConversationKind {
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
    /// Sent by this account.
    pub outgoing: bool,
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
            outgoing: msg.outgoing(),
            sender_id: msg.sender().map(|s| s.id().to_string()),
            sender_name: msg.sender().and_then(|s| s.name().map(|n| n.to_string())),
            reply_to: msg.reply_to_message_id(),
            text: extract::extract_text(msg),
            media_type: extract::extract_media_type(msg),
            metadata: with_reactions(extract::extract_media_metadata(msg), &msg.raw),
        }
    }
}

/// Add the message's reactions to its metadata. A message without any is left
/// alone: removals come as updates of their own.
fn with_reactions(
    metadata: Option<serde_json::Value>,
    raw: &tl::enums::Message,
) -> Option<serde_json::Value> {
    let reactions = match raw {
        tl::enums::Message::Message(m) => m.reactions.as_ref(),
        _ => None,
    };
    let Some(reactions) = reactions.map(super::reactions::stored_form) else {
        return metadata;
    };
    let mut meta = metadata.unwrap_or_else(|| serde_json::json!({}));
    meta["reactions"] = reactions.into();
    Some(meta)
}

/// Add `is_from_me: true` to an outgoing message's metadata, so
/// `new_message` hooks skip messages this account sent.
fn own_flag(metadata: Option<serde_json::Value>, outgoing: bool) -> Option<serde_json::Value> {
    if !outgoing {
        return metadata;
    }
    let mut meta = metadata.unwrap_or_else(|| serde_json::json!({}));
    if let Some(obj) = meta.as_object_mut() {
        obj.insert("is_from_me".into(), serde_json::Value::Bool(true));
    }
    Some(meta)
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
        metadata: own_flag(f.metadata.clone(), f.outgoing),
        context_id: Some(ids::conversation_external_id(connection_id, chat_id)),
        context: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(db: &Database, chat: &str) -> String {
        let c = Conversation {
            id: ids::conversation_row_id("tg", chat),
            connection_id: "tg".into(),
            connector: "telegram".into(),
            external_id: ids::conversation_external_id("tg", chat),
            name: Some(format!("chat {chat}")),
            kind: ConversationKind::Group,
            last_message_at: Some(100),
            unread_count: 2,
            is_muted: false,
            metadata: None,
        };
        db.upsert_conversation(&c).unwrap();
        c.id
    }

    fn store(db: &Database, chat: &str, id: i32) -> String {
        let conv = ids::conversation_row_id("tg", chat);
        let m = build_void_message(
            &TgMessageFields {
                id,
                date: id as i64,
                ..Default::default()
            },
            "tg",
            chat,
            &conv,
        );
        db.upsert_message(&m).unwrap();
        m.id
    }

    /// CORE-04: an outgoing message is flagged so hooks skip it.
    #[test]
    fn outgoing_messages_are_flagged_as_own() {
        let own = build_void_message(
            &TgMessageFields {
                id: 1,
                outgoing: true,
                ..Default::default()
            },
            "tg",
            "42",
            "tg-42",
        );
        assert_eq!(own.metadata.unwrap()["is_from_me"], true);
        let other = build_void_message(
            &TgMessageFields {
                id: 2,
                ..Default::default()
            },
            "tg",
            "42",
            "tg-42",
        );
        assert!(other.metadata.is_none());
    }

    /// TG-08: a channel deletion removes the message of that channel only.
    #[test]
    fn channel_deletion_removes_only_that_chat() {
        let db = Database::open_in_memory().unwrap();
        group(&db, "-1001234567890");
        group(&db, "-1009999999999");
        let a = store(&db, "-1001234567890", 5);
        let b = store(&db, "-1009999999999", 5);
        assert_eq!(
            apply_deletion(&db, "tg", Some(1234567890), &[5]).unwrap(),
            1
        );
        assert!(db.get_message(&a).unwrap().is_none());
        assert!(db.get_message(&b).unwrap().is_some());
    }

    /// TG-08: a non-channel deletion is found among private chats and basic
    /// groups, never in channels.
    #[test]
    fn private_deletion_searches_non_channel_chats() {
        let db = Database::open_in_memory().unwrap();
        group(&db, "42");
        group(&db, "-1001234567890");
        let private = store(&db, "42", 7);
        let channel = store(&db, "-1001234567890", 7);
        assert_eq!(apply_deletion(&db, "tg", None, &[7]).unwrap(), 1);
        assert!(db.get_message(&private).unwrap().is_none());
        assert!(db.get_message(&channel).unwrap().is_some());
    }

    /// CH-20: the id of a basic group can look like that of a channel.
    #[test]
    fn a_basic_group_whose_id_starts_with_100_is_not_a_channel() {
        let db = Database::open_in_memory().unwrap();
        group(&db, "-1001234567");
        let message = store(&db, "-1001234567", 7);
        assert_eq!(apply_deletion(&db, "tg", None, &[7]).unwrap(), 1);
        assert!(db.get_message(&message).unwrap().is_none());
    }

    /// TG-08: an edit keeps the conversation's last activity and unread
    /// count; an unknown name keeps the stored name.
    #[test]
    fn edit_does_not_move_conversation_and_keeps_name() {
        let db = Database::open_in_memory().unwrap();
        let conv = group(&db, "42");
        let existing = db.get_conversation(&conv).unwrap().unwrap();
        let c = live_conversation(
            Some(&existing),
            "tg",
            "42",
            None,
            ConversationKind::Group,
            50,
            false,
            true,
        );
        assert_eq!(c.last_message_at, Some(100));
        assert_eq!(c.unread_count, 2);
        assert_eq!(c.name.as_deref(), Some("chat 42"));

        let c = live_conversation(
            Some(&existing),
            "tg",
            "42",
            None,
            ConversationKind::Group,
            150,
            false,
            false,
        );
        assert_eq!(c.last_message_at, Some(150));
        assert_eq!(c.unread_count, 3, "unread is counted, not reset to 1");

        let c = live_conversation(
            Some(&existing),
            "tg",
            "42",
            Some("renamed"),
            ConversationKind::Group,
            150,
            true,
            false,
        );
        assert_eq!(c.unread_count, 0);
        assert_eq!(c.name.as_deref(), Some("renamed"));
    }

    fn live(db: &Database, id: i32, text: &str, edited: bool) -> Option<Message> {
        let chat = LiveChat {
            id: "42".into(),
            name: Some("Alice"),
            kind: ConversationKind::Dm,
        };
        let fields = TgMessageFields {
            id,
            date: 100 + i64::from(id),
            text: Some(text.into()),
            ..Default::default()
        };
        store_live(db, "tg", &chat, &fields, edited).unwrap()
    }

    /// CH-21: an update Telegram sends twice is one unread message.
    #[test]
    fn a_repeated_update_is_counted_once() {
        let db = Database::open_in_memory().unwrap();
        for id in [1, 1, 2, 1] {
            live(&db, id, "x", false);
        }
        let conv = db.get_conversation("tg-42").unwrap().unwrap();
        assert_eq!(conv.unread_count, 2);
        assert_eq!(conv.last_message_at, Some(102));
        assert_eq!(conv.name.as_deref(), Some("Alice"));
    }

    /// CH-8: the edit of a message void does not have is not a new message.
    #[test]
    fn an_edit_updates_only_a_stored_message() {
        let db = Database::open_in_memory().unwrap();
        assert!(live(&db, 1, "old", true).is_none());
        assert!(db.get_conversation("tg-42").unwrap().is_none());
        let id = live(&db, 1, "first", false).unwrap().id;
        live(&db, 1, "second", true).unwrap();
        let body = db.get_message(&id).unwrap().unwrap().body;
        assert_eq!(body.as_deref(), Some("second"));
        let conv = db.get_conversation("tg-42").unwrap().unwrap();
        assert_eq!(conv.unread_count, 1);
    }

    /// CH-1: a short update has no description of the chat; the message was
    /// dropped.
    #[tokio::test]
    async fn a_message_without_a_described_chat_is_stored() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("tg.json").to_string_lossy().into_owned();
        let connector = super::super::TelegramConnector::new("tg", &session, None, None);
        let conn = connector.open().unwrap();
        let db = Arc::new(Database::open_in_memory().unwrap());
        live(&db, 1, "first", false);

        let short = tl::types::UpdateShortSentMessage {
            out: false,
            id: 2,
            pts: 1,
            pts_count: 1,
            date: 1_700_000_000,
            media: None,
            entities: None,
            ttl_period: None,
        };
        let msg = TgMessage::from_raw_short_updates(
            &conn.client,
            short,
            grammers_client::message::InputMessage::new().text("hello"),
            grammers_session::types::PeerRef {
                id: PeerId::user_unchecked(42),
                auth: Default::default(),
            },
        );
        assert!(msg.peer().is_none(), "not described");
        handle_new_message(
            &conn.client,
            &db,
            "tg",
            &Default::default(),
            &Default::default(),
            &msg,
            false,
        )
        .await
        .unwrap();
        let stored = db.get_message("tg-42-2").unwrap().unwrap();
        assert_eq!(stored.body.as_deref(), Some("hello"));
        assert_eq!(stored.sender, "42");
        assert_eq!(stored.sender_name.as_deref(), Some("Alice"));
        let conv = db.get_conversation("tg-42").unwrap().unwrap();
        assert_eq!((conv.kind, conv.unread_count), (ConversationKind::Dm, 2));
        assert_eq!(conv.name.as_deref(), Some("Alice"));
    }

    /// R2-CH-10: Telegram did not describe the chat when it was created; it is
    /// asked again.
    #[tokio::test]
    async fn a_chat_without_a_name_gets_one_later() {
        use grammers_tl_types::{Deserializable, Serializable};

        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("tg.json").to_string_lossy().into_owned();
        let connector = super::super::TelegramConnector::new("tg", &session, None, None);
        let conn = connector.open().unwrap();
        let db = Arc::new(Database::open_in_memory().unwrap());
        let chat = LiveChat {
            id: "42".into(),
            name: None,
            kind: ConversationKind::Dm,
        };
        let first = TgMessageFields {
            id: 1,
            ..Default::default()
        };
        store_live(&db, "tg", &chat, &first, false).unwrap();

        // Flags (`first_name` is bit 1), more flags, id, name.
        let bytes = [
            2u32.to_bytes(),
            0u32.to_bytes(),
            42i64.to_bytes(),
            "Alice".to_string().to_bytes(),
        ]
        .concat();
        let raw = tl::types::User::from_bytes(&bytes).unwrap();
        let alice = Peer::User(grammers_client::peer::User::from_raw(
            &conn.client,
            raw.into(),
        ));
        let people = People::default();
        people.remember(alice);
        let msg = TgMessage::from_raw_short_updates(
            &conn.client,
            tl::types::UpdateShortSentMessage {
                out: false,
                id: 2,
                pts: 1,
                pts_count: 1,
                date: 1_700_000_000,
                media: None,
                entities: None,
                ttl_period: None,
            },
            grammers_client::message::InputMessage::new().text("hello"),
            grammers_session::types::PeerRef {
                id: PeerId::user_unchecked(42),
                auth: Default::default(),
            },
        );
        let avatars = Default::default();
        handle_new_message(&conn.client, &db, "tg", &avatars, &people, &msg, false)
            .await
            .unwrap();
        let conv = db.get_conversation("tg-42").unwrap().unwrap();
        assert_eq!(conv.name.as_deref(), Some("Alice"));
    }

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
