//! History sync, message handling, and QR rendering.

use tracing::{debug, warn};

use wa_rs::proto_helpers::MessageExt;
use wa_rs::types::message::MessageInfo;
use wa_rs_proto::whatsapp::{Conversation as WaConversation, Message as WaMessage};

use void_core::db::{Database, MessageChange};
use void_core::models::*;
use void_core::reactions::ReactionChange;

use super::avatars;
use super::changes;
use super::extract::{extract_media_metadata, extract_media_type, extract_quoted_id, extract_text};
use super::jid_alias;
use super::mentions;
use super::reaction::own_reaction;
use super::receipts;
use super::self_chat::{OwnIdentity, SELF_CHAT_DISPLAY_NAME};

/// Returns true for system/protocol messages that have no user-visible content.
///
/// A group message can carry the sender's encryption key next to its text
/// (WhatsApp resends it that way to a device that lacks the key): a key makes
/// a system message only on its own.
pub(super) fn is_system_message(msg: &WaMessage) -> bool {
    let base = msg.get_base_message();
    base.protocol_message.is_some()
        || base.sticker_sync_rmr_message.is_some()
        || base.keep_in_chat_message.is_some()
        || base.pin_in_chat_message.is_some()
        || (carries_sender_key(base) && !has_content(base))
}

fn carries_sender_key(base: &WaMessage) -> bool {
    base.sender_key_distribution_message.is_some()
        || base
            .fast_ratchet_key_sender_key_distribution_message
            .is_some()
}

fn has_content(base: &WaMessage) -> bool {
    base.reaction_message.is_some()
        || extract_text(base).is_some()
        || extract_media_type(base).is_some()
}

/// Stores one history conversation and its messages. Returns the number stored.
///
/// `wa-rs` 0.2 never dispatches `Event::HistorySync`. It streams the backfill
/// one conversation at a time as `Event::JoinedGroup(LazyConversation)` (see
/// `history_sync.rs`, "Receive and dispatch lazy conversations as they come
/// in"), which is what this handles.
///
/// Measured on a fresh pairing before the fix: 775 conversations parsed by
/// `wa-rs`, 4 rows stored, and not a single "history sync" line in the log.
pub(super) fn store_conversation(
    db: &Database,
    connection_id: &str,
    own_identity: &OwnIdentity,
    conv: &WaConversation,
) -> anyhow::Result<u64> {
    // History is backfill, not news: it must not spawn a hook agent per old
    // message (CORE-04).
    void_core::hooks::without_hooks_sync(|| {
        store_conversation_quiet(db, connection_id, own_identity, conv)
    })
}

fn store_conversation_quiet(
    db: &Database,
    connection_id: &str,
    own_identity: &OwnIdentity,
    conv: &WaConversation,
) -> anyhow::Result<u64> {
    let mut total_stored = 0u64;
    if conv.id.is_empty() {
        return Ok(0);
    }
    let chat_jid = &own_identity
        .stored_self_chat(db, connection_id, &conv.id)
        .unwrap_or_else(|| jid_alias::canonical_chat_jid(db, connection_id, &conv.id, None));
    let is_group = chat_jid.ends_with("@g.us");
    let conv_id = format!("wa_{connection_id}_{chat_jid}");

    let existing = db.get_conversation(&conv_id)?;
    let last_ts = conv
        .messages
        .iter()
        .filter_map(|m| m.message.as_ref()?.message_timestamp)
        .max()
        .map(|t| t as i64);

    // History comes in chunks, also while live messages are stored: a chunk
    // that does not say the name must not reset it.
    let stored = existing.as_ref();
    let conv_name = conv
        .name
        .clone()
        .filter(|name| !name.is_empty())
        .or_else(|| stored.and_then(|c| c.name.clone()))
        .unwrap_or_else(|| chat_jid.clone());
    // The count is of the pairing: once something was read since, the place of
    // each message says more.
    let unread = if db.known_read_up_to(&conv_id)?.is_none() {
        let marked = conv.marked_as_unread.unwrap_or(false);
        let counted = conv.unread_count.map(i64::from);
        let counted = counted.max(marked.then_some(1));
        counted.max(stored.and_then(|c| c.unread_count))
    } else {
        None
    };

    let is_self = own_identity.is_self_chat(chat_jid);
    let conversation = Conversation {
        id: conv_id.clone(),
        connection_id: connection_id.to_string(),
        connector: "whatsapp".into(),
        external_id: chat_jid.clone(),
        name: Some(if is_self {
            SELF_CHAT_DISPLAY_NAME.to_string()
        } else {
            conv_name
        }),
        kind: conversation_kind(is_group, is_self),
        last_message_at: last_ts.max(stored.and_then(|c| c.last_message_at)),
        unread_count: None,
        is_muted: false,
        // Keeps the picture set by `avatars`.
        metadata: stored.and_then(|c| c.metadata.clone()),
    };
    db.upsert_conversation(&conversation)?;

    let mut sorted_msgs: Vec<_> = conv
        .messages
        .iter()
        .filter_map(|m| {
            let wmi = m.message.as_ref()?;
            let wa_msg = wmi.message.as_ref()?;
            let ts = wmi.message_timestamp? as i64;
            let key = &wmi.key;
            let msg_id = key.id.as_deref().unwrap_or_default();
            if msg_id.is_empty() {
                return None;
            }
            Some((wmi, wa_msg, ts, msg_id))
        })
        .collect();
    sorted_msgs.sort_by_key(|&(_, _, ts, _)| ts);

    let mut prev_context_id: Option<String> = None;
    let mut prev_ts: Option<i64> = None;

    for (wmi, wa_msg, msg_ts, msg_id) in &sorted_msgs {
        if is_system_message(wa_msg) || changes::is_revoked_stub(wmi) {
            continue;
        }

        let body = extract_text(wa_msg);
        let media_type = extract_media_type(wa_msg);
        let mut metadata = extract_media_metadata(wa_msg);

        if body.is_none() && media_type.is_none() {
            continue;
        }

        mentions::store(db, connection_id, wa_msg, body.as_deref(), &mut metadata);

        let from_me = wmi.key.from_me.unwrap_or(false);
        let sender_jid = if from_me {
            own_identity.own_sender(connection_id)
        } else if is_group {
            wmi.key
                .participant
                .clone()
                .or_else(|| wmi.participant.clone())
                .unwrap_or_else(|| chat_jid.clone())
        } else {
            chat_jid.clone()
        };

        let sender_name = wmi.push_name.clone();

        let previous = prev_context_id.as_deref().zip(prev_ts);
        let context_id = next_context_id(connection_id, chat_jid, previous, *msg_ts);

        prev_context_id = Some(context_id.clone());
        prev_ts = Some(*msg_ts);

        let reply_to_id = extract_quoted_id(wa_msg);

        let message = void_core::models::Message {
            id: format!("wa_{connection_id}_{msg_id}"),
            conversation_id: conv_id.clone(),
            connection_id: connection_id.to_string(),
            connector: "whatsapp".into(),
            external_id: msg_id.to_string(),
            sender: sender_jid,
            sender_name,
            sender_avatar_url: None,
            body,
            timestamp: *msg_ts,
            synced_at: None,
            is_archived: false,
            is_saved: false,
            reply_to_id,
            media_type,
            metadata: receipts::with_delivery(
                with_edited_at(
                    with_from_me(metadata, from_me),
                    changes::is_new_version(wa_msg).then_some(*msg_ts),
                ),
                receipts::of_history(db, connection_id, wmi, is_group, own_identity),
            ),
            context_id: Some(context_id),
            context: None,
            is_from_me: Some(from_me),
            // Until the count is applied, below.
            is_read: unread.map(|_| true),
            mentions: None,
        };
        // Asked before the write, which keeps the stored reactions.
        let import_reactions =
            !wmi.reactions.is_empty() && !has_stored_reactions(db, connection_id, msg_id)?;
        db.upsert_message(&message)?;
        if import_reactions {
            for reaction in &wmi.reactions {
                if let Some(change) =
                    history_reaction(db, connection_id, own_identity, chat_jid, reaction)
                {
                    db.apply_reaction_change(&message.id, &change)?;
                }
            }
        }
        total_stored += 1;
    }

    if let Some(unread) = unread {
        db.set_unread_count(&conv_id, unread)?;
    }

    // Once every message is stored: a page can list a change before its message.
    for (wmi, wa_msg, msg_ts, _) in &sorted_msgs {
        let Some(received) = changes::parse(wa_msg, *msg_ts) else {
            continue;
        };
        let author = if wmi.key.from_me.unwrap_or(false) {
            changes::own_author(own_identity, connection_id)
        } else if is_group {
            let sender = wmi.key.participant.clone();
            changes::other_author(
                db,
                connection_id,
                sender.or_else(|| wmi.participant.clone()),
            )
        } else {
            changes::other_author(db, connection_id, [conv.id.clone(), chat_jid.clone()])
        };
        changes::apply(db, connection_id, chat_jid, &received, &author)?;
    }
    // The phone keeps an empty message where one was deleted, by its author or
    // by an admin. It does not say when.
    for wmi in conv.messages.iter().filter_map(|m| m.message.as_ref()) {
        let Some(id) = wmi
            .key
            .id
            .as_deref()
            .filter(|_| changes::is_revoked_stub(wmi))
        else {
            continue;
        };
        if let Some(stored) = db.find_message_by_external_id(connection_id, id)? {
            if stored.conversation_id == conv_id {
                db.mark_message_deleted(&stored.id, chrono::Utc::now().timestamp())?;
            }
        }
    }

    Ok(total_stored)
}

/// Whether void already knows the reactions of a message, removed ones
/// included. Those came live or from an earlier chunk; a chunk may have been
/// written before them.
fn has_stored_reactions(db: &Database, connection_id: &str, msg_id: &str) -> anyhow::Result<bool> {
    Ok(db
        .find_message_by_external_id(connection_id, msg_id)?
        .and_then(|m| m.metadata)
        .is_some_and(|m| {
            ["reactions", "reactions_updated_at"]
                .iter()
                .any(|key| m.get(key).is_some())
        }))
}

/// A reaction listed with its message in the history. `None` when it is empty
/// or does not say who reacted.
fn history_reaction(
    db: &Database,
    connection_id: &str,
    own_identity: &OwnIdentity,
    chat_jid: &str,
    reaction: &wa_rs_proto::whatsapp::Reaction,
) -> Option<ReactionChange> {
    let emoji = reaction.text.clone().filter(|text| !text.is_empty())?;
    let key = reaction.key.as_ref()?;
    if key.from_me.unwrap_or(false) {
        return Some(own_reaction(own_identity, connection_id, None, Some(emoji)));
    }
    let sender = match &key.participant {
        Some(participant) if !participant.is_empty() => participant.clone(),
        _ if chat_jid.ends_with("@g.us") => return None,
        _ => chat_jid.to_string(),
    };
    Some(reaction_of(db, connection_id, sender, None, Some(emoji)))
}

/// The change for the reaction of someone else.
fn reaction_of(
    db: &Database,
    connection_id: &str,
    sender: String,
    name: Option<&str>,
    emoji: Option<String>,
) -> ReactionChange {
    ReactionChange::Single {
        aliases: jid_alias::lookup(db, connection_id, &sender)
            .into_iter()
            .collect(),
        sender_name: Some(name.unwrap_or(&sender).to_string()),
        sender,
        is_from_me: false,
        emoji,
    }
}

/// Mark my own messages in their metadata (`"is_from_me": true`), so a
/// consumer does not have to match `sender` against my JIDs.
fn with_from_me(metadata: Option<serde_json::Value>, from_me: bool) -> Option<serde_json::Value> {
    if !from_me {
        return metadata;
    }
    let mut meta = metadata
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}));
    meta["is_from_me"] = true.into();
    Some(meta)
}

fn with_edited_at(
    metadata: Option<serde_json::Value>,
    edited_at: Option<i64>,
) -> Option<serde_json::Value> {
    let Some(at) = edited_at else {
        return metadata;
    };
    let mut meta = metadata.unwrap_or_else(|| serde_json::json!({}));
    meta[EDITED_AT] = at.into();
    Some(meta)
}

pub(super) struct StoredMessageInfo {
    pub conv_name: String,
    pub body_preview: String,
    pub timestamp: i64,
}

/// The JID the chat of a live message is stored under.
pub(super) fn live_chat_jid(
    db: &Database,
    connection_id: &str,
    info: &MessageInfo,
    own_identity: &OwnIdentity,
) -> String {
    let raw_chat_jid = info.source.chat.to_string();
    if info.source.is_group {
        return raw_chat_jid;
    }
    if let Some(own) = own_identity.stored_self_chat(db, connection_id, &raw_chat_jid) {
        return own;
    }
    // The other identity of the chat: the sender's for an inbound DM,
    // the recipient's for my own.
    let alt = if info.source.is_from_me {
        info.source.recipient_alt.as_ref()
    } else {
        info.source.sender_alt.as_ref()
    }
    .map(|j| j.to_non_ad().to_string());
    jid_alias::canonical_chat_jid(db, connection_id, &raw_chat_jid, alt.as_deref())
}

pub(super) fn handle_message(
    db: &Database,
    connection_id: &str,
    msg: &WaMessage,
    info: &MessageInfo,
    own_identity: &OwnIdentity,
) -> anyhow::Result<Option<StoredMessageInfo>> {
    if is_system_message(msg) {
        debug!(msg_id = %info.id, "skipping system message");
        return Ok(None);
    }

    let base = msg.get_base_message();

    if let Some(ref reaction) = base.reaction_message {
        handle_reaction(db, connection_id, reaction, info, own_identity)?;
        return Ok(None);
    }

    // `sender` carries the device suffix of the stanza's `from`; store the
    // bare user JID, and the same value for my own messages on every path.
    let sender_jid = if info.source.is_from_me {
        own_identity.own_sender(connection_id)
    } else {
        info.source.sender.to_non_ad().to_string()
    };
    let is_group = info.source.is_group;
    let chat_jid = live_chat_jid(db, connection_id, info, own_identity);
    let is_self = own_identity.is_self_chat(&chat_jid);

    let conv_id = format!("wa_{connection_id}_{chat_jid}");
    let msg_ts = info.timestamp.timestamp();
    let edited = changes::is_new_version(msg);
    if let Some(stored) = db.find_message_by_external_id(connection_id, &info.id)? {
        // The sender picks the id: another member of the group could send a
        // message with this one's to replace it.
        if !changes::live_author(db, connection_id, info, own_identity).may_change(&stored) {
            warn!(msg_id = %info.id, "ignored a WhatsApp message with the id of someone else's");
            return Ok(None);
        }
        if let (true, true, Some(body)) =
            (edited, stored.conversation_id == conv_id, extract_text(msg))
        {
            db.change_stored_message(
                &stored.id,
                &MessageChange::Edited {
                    mentions: Some(mentions::read(db, connection_id, msg, &body)),
                    body,
                    at: msg_ts,
                },
            )?;
            return Ok(None);
        }
    }
    let conversation = live_conversation(
        db.get_conversation(&conv_id)?,
        LiveConversationInput {
            conv_id: &conv_id,
            connection_id,
            chat_jid: &chat_jid,
            sender_jid: &sender_jid,
            push_name: &info.push_name,
            is_group,
            is_self,
            is_from_me: info.source.is_from_me,
            timestamp: msg_ts,
        },
    );
    db.upsert_conversation(&conversation)?;

    let body = extract_text(msg);
    let media_type = extract_media_type(msg);
    let mut metadata = extract_media_metadata(msg);

    if body.is_none() && media_type.is_none() {
        debug!(msg_id = %info.id, "skipping message with no extractable content");
        return Ok(None);
    }

    mentions::store(db, connection_id, msg, body.as_deref(), &mut metadata);
    let context_id = context_id_for(db, connection_id, &conv_id, &chat_jid, msg_ts);

    let sender_avatar_url = avatars::cached_url(db, connection_id, &sender_jid);
    let message = void_core::models::Message {
        id: format!("wa_{connection_id}_{}", info.id),
        conversation_id: conv_id,
        connection_id: connection_id.to_string(),
        connector: "whatsapp".into(),
        external_id: info.id.clone(),
        sender: sender_jid,
        sender_name: if info.push_name.is_empty() {
            None
        } else {
            Some(info.push_name.clone())
        },
        sender_avatar_url,
        body,
        timestamp: msg_ts,
        synced_at: None,
        is_archived: false,
        is_saved: false,
        reply_to_id: extract_quoted_id(msg),
        media_type,
        metadata: receipts::with_delivery(
            with_edited_at(
                with_from_me(metadata, info.source.is_from_me),
                edited.then_some(msg_ts),
            ),
            (info.source.is_from_me && !edited).then(|| receipts::sent(msg_ts, is_group)),
        ),
        context_id: Some(context_id),
        context: None,
        is_from_me: Some(info.source.is_from_me),
        is_read: (!info.source.is_from_me).then_some(false),
        mentions: None,
    };
    db.upsert_message(&message)?;

    let conv_name = conversation.name.unwrap_or(chat_jid);
    let body_preview: String = message
        .body
        .as_deref()
        .unwrap_or("")
        .chars()
        .take(80)
        .collect();

    debug!(msg_id = %info.id, chat = %conv_name, "stored WA message");
    Ok(Some(StoredMessageInfo {
        conv_name,
        body_preview,
        timestamp: msg_ts,
    }))
}

pub(super) struct LiveConversationInput<'a> {
    pub conv_id: &'a str,
    pub connection_id: &'a str,
    pub chat_jid: &'a str,
    pub sender_jid: &'a str,
    pub push_name: &'a str,
    pub is_group: bool,
    pub is_self: bool,
    pub is_from_me: bool,
    pub timestamp: i64,
}

/// The conversation row to write for a live message.
///
/// The upsert replaces name, kind, unread count and metadata, while a live
/// message only says who sent this one message. So an existing conversation
/// keeps what history sync (or an earlier message) stored, and the name only
/// changes for an inbound 1:1 message carrying the contact's push name: a
/// group is never renamed to its JID, and my own message from the phone
/// never renames a chat after me.
pub(super) fn live_conversation(
    existing: Option<Conversation>,
    input: LiveConversationInput<'_>,
) -> Conversation {
    let kind = conversation_kind(input.is_group, input.is_self);
    let inbound_dm_name =
        (!input.is_group && !input.is_self && !input.is_from_me && !input.push_name.is_empty())
            .then(|| input.push_name.to_string());

    match existing {
        Some(mut conv) => {
            conv.last_message_at = conv.last_message_at.max(Some(input.timestamp));
            // Keeps the one stored.
            conv.unread_count = None;
            if input.is_self {
                conv.name = Some(SELF_CHAT_DISPLAY_NAME.to_string());
                conv.kind = ConversationKind::SelfChat;
            } else if let Some(name) = inbound_dm_name {
                conv.name = Some(name);
            }
            conv
        }
        None => Conversation {
            id: input.conv_id.to_string(),
            connection_id: input.connection_id.to_string(),
            connector: "whatsapp".into(),
            external_id: input.chat_jid.to_string(),
            name: Some(if input.is_self {
                SELF_CHAT_DISPLAY_NAME.to_string()
            } else if let Some(name) = inbound_dm_name {
                name
            } else if input.is_group || input.is_from_me {
                // Placeholder until history sync brings the real name.
                input.chat_jid.to_string()
            } else {
                input.sender_jid.to_string()
            }),
            kind,
            last_message_at: Some(input.timestamp),
            unread_count: Some(0),
            is_muted: false,
            metadata: None,
        },
    }
}

/// Context window id for a new message: joins the previous message's context
/// when it is less than an hour older, starts a new one otherwise.
fn context_id_for(
    db: &Database,
    connection_id: &str,
    conv_id: &str,
    chat_jid: &str,
    msg_ts: i64,
) -> String {
    let last = db.last_message_in_conversation(conv_id).ok().flatten();
    let previous_id = last.as_ref().map(|prev| {
        prev.context_id
            .clone()
            .unwrap_or_else(|| new_context_id(connection_id, chat_jid, prev.timestamp))
    });
    let previous = previous_id.as_deref().zip(last.map(|prev| prev.timestamp));
    next_context_id(connection_id, chat_jid, previous, msg_ts)
}

/// Messages less than this far apart share a context group.
const CONTEXT_WINDOW_SECS: i64 = 3600;

fn new_context_id(connection_id: &str, chat_jid: &str, ts: i64) -> String {
    format!("wa_{connection_id}-group-{chat_jid}-{ts}")
}

/// Context group of a message at `msg_ts`: the previous message's group
/// (`(id, timestamp)`) when it is within the window, else a new one.
fn next_context_id(
    connection_id: &str,
    chat_jid: &str,
    previous: Option<(&str, i64)>,
    msg_ts: i64,
) -> String {
    match previous {
        Some((id, ts)) if (msg_ts - ts).abs() <= CONTEXT_WINDOW_SECS => id.to_string(),
        _ => new_context_id(connection_id, chat_jid, msg_ts),
    }
}

/// Kind of a conversation, the same way on every path.
fn conversation_kind(is_group: bool, is_self: bool) -> ConversationKind {
    if is_group {
        ConversationKind::Group
    } else if is_self {
        ConversationKind::SelfChat
    } else {
        ConversationKind::Dm
    }
}

/// Store a message this connection just sent (`void send` / `void reply`).
///
/// WhatsApp does not echo a device's own sends back to that device, so unlike
/// messages sent from the phone they never come back through sync: without
/// this they never reach the store (issue #153). Stored like a synced own
/// message: id from the send, sender = the account's own LID (phone JID when
/// the LID is unknown), `reply_to_id` = the quoted stanza for a quote reply.
///
/// An existing conversation keeps its name and kind; a new one is created
/// with the chat JID as name until sync renames it.
pub(super) fn store_sent_message(
    db: &Database,
    connection_id: &str,
    own_identity: &OwnIdentity,
    chat_jid: &str,
    msg_id: &str,
    msg: &WaMessage,
    timestamp: i64,
) -> anyhow::Result<()> {
    // A message void itself sent is not an event for the hooks: storing it
    // must not trigger the agent that sent it (CORE-04).
    void_core::hooks::without_hooks_sync(|| {
        store_sent_message_quiet(
            db,
            connection_id,
            own_identity,
            chat_jid,
            msg_id,
            msg,
            timestamp,
        )
    })
}

fn store_sent_message_quiet(
    db: &Database,
    connection_id: &str,
    own_identity: &OwnIdentity,
    chat_jid: &str,
    msg_id: &str,
    msg: &WaMessage,
    timestamp: i64,
) -> anyhow::Result<()> {
    let chat_jid = &own_identity
        .stored_self_chat(db, connection_id, chat_jid)
        .unwrap_or_else(|| jid_alias::canonical_chat_jid(db, connection_id, chat_jid, None));
    let chat_jid = chat_jid.as_str();
    let conv_id = format!("wa_{connection_id}_{chat_jid}");
    let conversation = match db.get_conversation(&conv_id)? {
        Some(mut existing) => {
            existing.last_message_at = existing.last_message_at.max(Some(timestamp));
            existing
        }
        None => {
            let is_self = own_identity.is_self_chat(chat_jid);
            Conversation {
                id: conv_id.clone(),
                connection_id: connection_id.to_string(),
                connector: "whatsapp".into(),
                external_id: chat_jid.to_string(),
                name: Some(if is_self {
                    SELF_CHAT_DISPLAY_NAME.to_string()
                } else {
                    chat_jid.to_string()
                }),
                kind: conversation_kind(chat_jid.ends_with("@g.us"), is_self),
                last_message_at: Some(timestamp),
                unread_count: None,
                is_muted: false,
                metadata: None,
            }
        }
    };
    db.upsert_conversation(&conversation)?;

    let sender = own_identity.own_sender(connection_id);
    let context_id = context_id_for(db, connection_id, &conv_id, chat_jid, timestamp);
    let sender_avatar_url = avatars::cached_url(db, connection_id, &sender);
    let body = extract_text(msg);
    let mut metadata = extract_media_metadata(msg);
    mentions::store(db, connection_id, msg, body.as_deref(), &mut metadata);
    let message = void_core::models::Message {
        id: format!("wa_{connection_id}_{msg_id}"),
        conversation_id: conv_id,
        connection_id: connection_id.to_string(),
        connector: "whatsapp".into(),
        external_id: msg_id.to_string(),
        sender,
        sender_name: None,
        sender_avatar_url,
        body,
        timestamp,
        synced_at: None,
        is_archived: false,
        is_saved: false,
        reply_to_id: extract_quoted_id(msg),
        media_type: extract_media_type(msg),
        metadata: receipts::with_delivery(
            with_from_me(metadata, true),
            Some(receipts::sent(timestamp, chat_jid.ends_with("@g.us"))),
        ),
        context_id: Some(context_id),
        context: None,
        is_from_me: Some(true),
        is_read: None,
        mentions: None,
    };
    db.upsert_message(&message)?;
    debug!(msg_id = %msg_id, chat = %chat_jid, "stored sent WA message");
    Ok(())
}

fn handle_reaction(
    db: &Database,
    connection_id: &str,
    reaction: &wa_rs_proto::whatsapp::message::ReactionMessage,
    info: &MessageInfo,
    own_identity: &OwnIdentity,
) -> anyhow::Result<()> {
    let target_id = reaction
        .key
        .as_ref()
        .and_then(|k| k.id.as_ref())
        .ok_or_else(|| anyhow::anyhow!("reaction has no target message key"))?;

    let emoji = reaction.text.clone().filter(|text| !text.is_empty());
    let name = Some(info.push_name.as_str()).filter(|name| !name.is_empty());
    let change = if info.source.is_from_me {
        own_reaction(own_identity, connection_id, name, emoji)
    } else {
        let sender = info.source.sender.to_non_ad().to_string();
        reaction_of(db, connection_id, sender, name, emoji)
    };

    let Some(original) = db.find_message_by_external_id(connection_id, target_id)? else {
        debug!(target_id, "reaction target message not found, skipping");
        return Ok(());
    };
    db.apply_reaction_change(&original.id, &change)?;
    debug!(target_id, "updated reaction on message");
    Ok(())
}

pub(super) fn render_qr(code: &str) {
    if let Err(e) = qr2term::print_qr(code) {
        eprintln!("Could not render QR code: {e}");
        eprintln!("Raw pairing code: {code}");
    }
}
