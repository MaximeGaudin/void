use std::sync::Arc;

use grammers_client::client::Client;
use grammers_client::message::Message as TgMessage;
use grammers_client::peer::Peer;
use grammers_client::update::Update;
use grammers_mtsender::UpdatesConfiguration;
use grammers_session::updates::UpdatesLike;
use grammers_tl_types as tl;
use tokio::sync::mpsc::Receiver;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use void_core::db::{
    ChangeAuthor, ChangeOutcome, ChangeTarget, Database, KnownName, MessageChange,
};
use void_core::mentions::{set_mentions, MentionKind};
use void_core::models::{Conversation, ConversationKind, Identity, Message, EDITED_AT};

use super::extract;
use super::ids;
use super::read_status;
use crate::mentions;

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
    let stream = stream.map_err(|e| anyhow::anyhow!("{e}"))?;

    info!(connection_id, "telegram live update stream started");

    // Not worth stopping the sync for.
    let learnt = cancel.run_until_cancelled(learn_own_id(client, db, connection_id));
    if let Some(Err(e)) = learnt.await {
        warn!(connection_id, error = %e, "cannot tell which old telegram messages are the user's");
    }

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

    let caught_up = super::scheduled::CatchUp::default();
    let caught_up = &caught_up;
    let mut stream = super::scheduled::Watched {
        source: stream,
        state: caught_up,
        db,
        connection_id,
    };
    let caught_up_task = caught_up.run(client, db, connection_id);
    tokio::pin!(caught_up_task);

    let avatars = super::avatars::Refresher::default();
    let avatars = &avatars;
    let updates_task = super::update_loop::run_update_loop(
        &mut stream,
        |update: Arc<Update>| async move {
            handle_update(client, db, connection_id, avatars, &update).await
        },
        cancel,
        super::update_loop::Backoff::default(),
        super::update_loop::STATE_FLUSH_INTERVAL,
    );

    // The backfill runs alongside the live stream; a fatal stream error ends
    // the sync right away instead of waiting for the backfill.
    tokio::pin!(backfill_task);
    tokio::pin!(updates_task);
    let mut backfill_running = true;
    loop {
        tokio::select! {
            _ = &mut backfill_task, if backfill_running => backfill_running = false,
            () = &mut caught_up_task => {}
            result = &mut updates_task => return result,
        }
    }
}

async fn handle_update(
    client: &Client,
    db: &Arc<Database>,
    connection_id: &str,
    avatars: &super::avatars::Refresher,
    update: &Update,
) -> anyhow::Result<()> {
    match update {
        Update::NewMessage(msg) => {
            handle_new_message(client, db, connection_id, avatars, msg, false).await?;
        }
        Update::MessageEdited(msg) => {
            handle_new_message(client, db, connection_id, avatars, msg, true).await?;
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
            super::read_state::apply_update(db, connection_id, &raw.raw)?;
            read_status::apply_update(db, connection_id, &raw.raw)?;
        }
        _ => {}
    }
    Ok(())
}

/// Leave a tombstone where messages were deleted. A channel/supergroup deletion names its chat; a
/// deletion elsewhere carries only ids from the account-wide counter shared
/// by private chats and basic groups, so it is looked up in those chats.
/// A message of a channel that is not stored yet becomes one on arrival; the
/// chat of the others is not known. Returns the number of messages deleted.
pub(crate) fn apply_deletion(
    db: &Database,
    connection_id: &str,
    channel_id: Option<i64>,
    msg_ids: &[i32],
) -> anyhow::Result<usize> {
    let chats: Vec<String> = match channel_id {
        Some(id) => vec![grammers_session::types::PeerId::channel_unchecked(id).to_string()],
        None => {
            let prefix = format!("telegram_{connection_id}_");
            db.list_conversations(Some(connection_id), Some("telegram"), i64::MAX, true)?
                .into_iter()
                .filter_map(|c| c.external_id.strip_prefix(&prefix).map(str::to_string))
                .filter(|chat| !is_channel_chat_id(chat))
                .collect()
        }
    };
    // Telegram does not say when.
    let at = chrono::Utc::now().timestamp();
    let mut removed = 0;
    for msg_id in msg_ids {
        for chat in &chats {
            let external_id = ids::message_external_id(connection_id, chat, *msg_id);
            let stored = db.find_message_by_external_id(connection_id, &external_id)?;
            if stored.is_none() && channel_id.is_none() {
                continue;
            }
            let outcome = db.apply_message_change(
                ChangeTarget {
                    connection_id,
                    external_id: &external_id,
                    conversation_id: &ids::conversation_row_id(connection_id, chat),
                },
                &ChangeAuthor::Trusted,
                &MessageChange::Deleted { at },
            )?;
            removed += usize::from(outcome == ChangeOutcome::Applied);
            if stored.is_some() {
                break;
            }
        }
    }
    Ok(removed)
}

/// Channels and supergroups have Bot API ids of the form `-100…`.
fn is_channel_chat_id(chat_id: &str) -> bool {
    chat_id.starts_with("-100")
}

/// The conversation row for a live message. Only a new message moves
/// `last_message_at` (an edit of an old message does not); an unknown name
/// keeps the stored one. A chat that starts has nothing unread before its
/// first message, which the store counts.
pub(crate) fn live_conversation(
    existing: Option<&Conversation>,
    connection_id: &str,
    chat_id: &str,
    name: Option<&str>,
    kind: ConversationKind,
    date: i64,
    edited: bool,
) -> Conversation {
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
        unread_count: (existing.is_none() && !edited).then_some(0),
        is_muted: existing.is_some_and(|c| c.is_muted),
        metadata: existing.and_then(|c| c.metadata.clone()),
    }
}

async fn handle_new_message(
    client: &Client,
    db: &Arc<Database>,
    connection_id: &str,
    avatars: &super::avatars::Refresher,
    msg: &TgMessage,
    edited: bool,
) -> anyhow::Result<()> {
    let peer = match msg.peer() {
        Some(p) => p,
        None => return Ok(()),
    };

    let chat_id = peer.id().to_string();
    let conv_id = ids::conversation_row_id(connection_id, &chat_id);
    let existing = db.get_conversation(&conv_id)?;
    let conv = live_conversation(
        existing.as_ref(),
        connection_id,
        &chat_id,
        peer.name(),
        conversation_kind(peer),
        msg.date().as_second(),
        edited,
    );
    db.upsert_conversation(&conv)?;
    let conv_name = conv.name.clone().unwrap_or_else(|| "?".to_string());

    let fields = TgMessageFields::from_message(msg);
    remember_sender(db, connection_id, &fields);
    let mut void_msg = build_void_message(&fields, connection_id, &chat_id, &conv_id);
    void_msg.sender_avatar_url = super::avatars::cached_url(db, connection_id, &void_msg.sender);
    if edited {
        let stored = db.get_message_exact(&void_msg.id)?;
        keep_edit_date(&mut void_msg, stored.as_ref());
    } else {
        let read_up_to = read_status::position(db, connection_id, &chat_id)?;
        read_status::set(&mut void_msg, msg.id(), conv.kind, read_up_to);
    }
    db.upsert_message(&void_msg)?;
    avatars.spawn(client, db, connection_id, peer);
    if let Some(sender) = msg.sender().filter(|s| s.id() != peer.id()) {
        avatars.spawn(client, db, connection_id, sender);
    }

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
    let direction = match (edited, msg.outgoing()) {
        (true, _) => "edited",
        (false, true) => "sent",
        (false, false) => "new",
    };
    void_core::status!(
        "[telegram:{connection_id}] {time} ({direction}) {conv_name} — {sender_name}: {preview}"
    );

    Ok(())
}

const OWN_ID_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

async fn learn_own_id(client: &Client, db: &Database, connection_id: &str) -> anyhow::Result<()> {
    let me = tokio::time::timeout(OWN_ID_TIMEOUT, client.get_me()).await??;
    let name = Some(me.full_name());
    let id = me.id().to_string();
    remember_person(db, connection_id, &id, name.as_deref(), me.username());
    store_own_id(db, connection_id, &id, name)
}

/// Keep the name of a person and which one has a username, to name those the
/// messages mention. A username is not looked up: Telegram limits it hard.
pub(super) fn remember_person(
    db: &Database,
    connection_id: &str,
    id: &str,
    name: Option<&str>,
    handle: Option<&str>,
) {
    let person = KnownName {
        name: name.filter(|n| !n.is_empty()).map(str::to_string),
        handle: handle.map(str::to_string),
        ..KnownName::default()
    };
    let by_handle = handle.map(|handle| {
        let person = KnownName {
            id: Some(id.to_string()),
            ..person.clone()
        };
        (format!("@{}", handle.to_lowercase()), person)
    });
    for (key, person) in [(id.to_string(), person)].into_iter().chain(by_handle) {
        if let Err(e) = db.remember_name(connection_id, MentionKind::User, &key, &person) {
            debug!(connection_id, error = %e, "cannot keep the name of a telegram user");
        }
    }
}

pub(super) fn remember_sender(db: &Database, connection_id: &str, fields: &TgMessageFields) {
    if let Some(id) = fields
        .sender_id
        .as_deref()
        .filter(|id| !id.starts_with('-'))
    {
        let (name, handle) = (&fields.sender_name, &fields.sender_handle);
        if name.is_some() || handle.is_some() {
            remember_person(db, connection_id, id, name.as_deref(), handle.as_deref());
        }
    }
}

/// Remember the user's id, and say who sent the messages stored before
/// `is_from_me` was. Those of a channel are signed by the channel, whoever
/// posted them, and some have no sender: they stay unknown.
fn store_own_id(
    db: &Database,
    connection_id: &str,
    id: &str,
    name: Option<String>,
) -> anyhow::Result<()> {
    let me = Identity::new([id.to_string()]).with_name(name);
    let me = db.record_identity(connection_id, crate::CONNECTOR_ID, &me)?;
    db.fill_is_from_me(connection_id, |m| {
        let is_user = !m.sender.starts_with('-');
        me.is_sender(m.sender).filter(|_| is_user)
    })?;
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
    pub sender_handle: Option<String>,
    pub reply_to: Option<i32>,
    pub text: Option<String>,
    pub media_type: Option<String>,
    pub metadata: Option<serde_json::Value>,
}

impl TgMessageFields {
    pub(crate) fn from_message(msg: &TgMessage) -> Self {
        let text = extract::extract_text(msg);
        let metadata = with_edit_date(
            with_reactions(extract::extract_media_metadata(msg), &msg.raw),
            &msg.raw,
        );
        Self {
            id: msg.id(),
            date: msg.date().as_second(),
            outgoing: msg.outgoing(),
            sender_id: msg.sender().map(|s| s.id().to_string()),
            sender_name: msg.sender().and_then(|s| s.name().map(|n| n.to_string())),
            reply_to: msg.reply_to_message_id(),
            sender_handle: msg.sender().and_then(|s| s.username().map(str::to_string)),
            media_type: extract::extract_media_type(msg),
            metadata: with_mentions(metadata, text.as_deref(), msg.fmt_entities()),
            text,
        }
    }
}

/// Add who the message mentions to its metadata. Without a mention it is only
/// said for a text where one could be expected.
fn with_mentions(
    metadata: Option<serde_json::Value>,
    text: Option<&str>,
    entities: Option<&Vec<tl::enums::MessageEntity>>,
) -> Option<serde_json::Value> {
    let text = text.unwrap_or_default();
    let found = mentions::read(text, entities.map_or(&[], Vec::as_slice));
    let mut metadata = metadata;
    if !found.is_empty() || text.contains('@') {
        set_mentions(&mut metadata, &found);
    }
    metadata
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

/// Add when the message was last edited to its metadata. Telegram also moves
/// that date for changes it asks clients not to show as an edit.
fn with_edit_date(
    metadata: Option<serde_json::Value>,
    raw: &tl::enums::Message,
) -> Option<serde_json::Value> {
    let tl::enums::Message::Message(m) = raw else {
        return metadata;
    };
    let Some(at) = m.edit_date.filter(|_| !m.edit_hide) else {
        return metadata;
    };
    let mut meta = metadata.unwrap_or_else(|| serde_json::json!({}));
    meta[EDITED_AT] = i64::from(at).into();
    Some(meta)
}

/// A live update holds the current version: when Telegram hides the edit, keep
/// the date of the last visible one, or the store takes it for an older version.
fn keep_edit_date(msg: &mut Message, stored: Option<&Message>) {
    if msg.edited_at().is_some() {
        return;
    }
    if let Some(at) = stored.and_then(Message::edited_at) {
        msg.metadata.get_or_insert_with(|| serde_json::json!({}))[EDITED_AT] = at.into();
    }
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
        is_from_me: Some(f.outgoing),
        is_read: None,
        mentions: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A message whose sender is not known (a short update) keeps its mentions,
    /// named when the person was seen before.
    #[test]
    fn mentions_are_stored_and_named() {
        let db = Database::open_in_memory().unwrap();
        let conv = group(&db, "42");
        remember_person(&db, "tg", "777", Some("Max"), Some("MaxG"));
        store_own_id(&db, "tg", "777", Some("Max".into())).unwrap();
        let seen = TgMessageFields {
            sender_id: Some("888".into()),
            sender_name: Some("Bob B.".into()),
            sender_handle: Some("Bobby".into()),
            ..Default::default()
        };
        remember_sender(&db, "tg", &seen);

        let read = |id: i32, text: &str, entities: Vec<tl::enums::MessageEntity>| {
            let fields = TgMessageFields {
                id,
                text: Some(text.into()),
                metadata: with_mentions(None, Some(text), Some(&entities)),
                ..Default::default()
            };
            let msg = build_void_message(&fields, "tg", "42", &conv);
            db.upsert_message(&msg).unwrap();
            let mut msgs = [db.get_message(&msg.id).unwrap().unwrap()];
            db.fill_mentions(&mut msgs, true).unwrap();
            let [msg] = msgs;
            msg
        };
        let at = |offset, length| tl::types::MessageEntityMention { offset, length }.into();
        let text = "@bobby @maxg @nobody";
        let msg = read(1, text, vec![at(0, 6), at(7, 5), at(13, 7)]);
        assert_eq!(msg.body.as_deref(), Some("@Bob B. @Max @nobody"));
        assert_eq!(msg.mentions_me(), Some(true));
        let mentions = msg.mentions.unwrap();
        assert_eq!(mentions[0].raw.as_deref(), Some("@bobby"));
        assert_eq!(mentions[0].is_me, Some(false));
        assert_eq!(mentions[2].name, None);

        // Edited: the new text says who is mentioned.
        let msg = read(1, "@bobby", vec![at(0, 6)]);
        assert_eq!(msg.mentions.unwrap().len(), 1);
        assert_eq!(read(1, "nobody", vec![]).mentions.unwrap(), []);
    }

    fn group(db: &Database, chat: &str) -> String {
        let c = Conversation {
            id: ids::conversation_row_id("tg", chat),
            connection_id: "tg".into(),
            connector: "telegram".into(),
            external_id: ids::conversation_external_id("tg", chat),
            name: Some(format!("chat {chat}")),
            kind: ConversationKind::Group,
            last_message_at: Some(100),
            unread_count: Some(2),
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
        assert_eq!(own.is_from_me, Some(true));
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
        assert_eq!(other.is_from_me, Some(false));
    }

    /// GH-226: messages stored before `is_from_me` was. A channel signs for
    /// whoever posted, and a message without sender says nothing.
    #[test]
    fn old_messages_are_attributed_by_sender_when_it_tells() {
        let db = Database::open_in_memory().unwrap();
        group(&db, "42");
        let senders = [
            (1, Some("777"), Some(true)),
            (2, Some("888"), Some(false)),
            (3, Some("-1001234567890"), None),
            (4, None, None),
        ];
        let row = |id: i32| ids::message_row_id("tg", "42", id);
        for (id, sender, _) in senders {
            let fields = TgMessageFields {
                id,
                sender_id: sender.map(str::to_string),
                ..Default::default()
            };
            let conv = ids::conversation_row_id("tg", "42");
            let mut m = build_void_message(&fields, "tg", "42", &conv);
            m.is_from_me = None;
            db.upsert_message(&m).unwrap();
        }
        store_own_id(&db, "tg", "777", Some("Max".into())).unwrap();
        for (id, _, expected) in senders {
            let m = db.get_message(&row(id)).unwrap().unwrap();
            assert_eq!(m.is_from_me, expected, "{id}");
        }
        let me = db.identity("tg").unwrap().unwrap();
        assert_eq!(me.ids, ["777"]);
        assert_eq!(me.name.as_deref(), Some("Max"));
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
        assert!(db.get_message(&a).unwrap().unwrap().is_deleted());
        assert!(!db.get_message(&b).unwrap().unwrap().is_deleted());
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
        assert!(db.get_message(&private).unwrap().unwrap().is_deleted());
        assert!(!db.get_message(&channel).unwrap().unwrap().is_deleted());
    }

    /// A deletion in a channel can come before the history page holding the
    /// message; a hidden edit keeps the date of the visible one.
    #[test]
    fn early_channel_deletion_and_hidden_edit() {
        let db = Database::open_in_memory().unwrap();
        group(&db, "-1001234567890");
        apply_deletion(&db, "tg", Some(1234567890), &[5]).unwrap();
        let id = store(&db, "-1001234567890", 5);
        assert!(db.get_message(&id).unwrap().unwrap().is_deleted());

        let id = store(&db, "-1001234567890", 6);
        db.mark_message_edited(&id, "v2", 50).unwrap();
        let stored = db.get_message(&id).unwrap().unwrap();
        let mut hidden = Message {
            body: Some("v2 with a preview".into()),
            metadata: None,
            ..stored.clone()
        };
        keep_edit_date(&mut hidden, Some(&stored));
        db.upsert_message(&hidden).unwrap();
        let now = db.get_message(&id).unwrap().unwrap();
        assert_eq!(now.body.as_deref(), Some("v2 with a preview"));
        assert_eq!(now.edited_at(), Some(50));
    }

    /// TG-08: an edit keeps the conversation's last activity; an unknown name
    /// keeps the stored name. The unread count is the store's.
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
            true,
        );
        assert_eq!(c.last_message_at, Some(100));
        assert_eq!(c.unread_count, None);
        assert_eq!(c.name.as_deref(), Some("chat 42"));

        let c = live_conversation(
            Some(&existing),
            "tg",
            "42",
            None,
            ConversationKind::Group,
            150,
            false,
        );
        assert_eq!(c.last_message_at, Some(150));
        assert_eq!(c.unread_count, None);

        let c = live_conversation(
            Some(&existing),
            "tg",
            "42",
            Some("renamed"),
            ConversationKind::Group,
            150,
            false,
        );
        assert_eq!(c.name.as_deref(), Some("renamed"));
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
                unread_count: None,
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
