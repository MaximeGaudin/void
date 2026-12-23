//! Mapping functions to convert Slack API types to void-core models.

use std::collections::HashMap;

use void_core::models::{Conversation, ConversationKind, Message, EDITED_AT};

use crate::api::{SlackConversation, SlackFile, SlackMessage, SlackReaction};

#[derive(Debug, Clone)]
pub(crate) struct CachedUser {
    pub name: String,
    pub avatar_url: Option<String>,
    /// The username, without `@`.
    pub handle: Option<String>,
}

pub(crate) fn map_conversation(
    conv: &SlackConversation,
    connection_id: &str,
    user_cache: &HashMap<String, CachedUser>,
) -> Conversation {
    let kind = if conv.is_im.unwrap_or(false) {
        ConversationKind::Dm
    } else if conv.is_group.unwrap_or(false) || conv.is_mpim.unwrap_or(false) {
        ConversationKind::Group
    } else {
        ConversationKind::Channel
    };

    let name = if conv.is_im.unwrap_or(false) {
        conv.user
            .as_deref()
            .and_then(|uid| user_cache.get(uid).map(|u| u.name.clone()))
            .or_else(|| conv.user.clone())
            .unwrap_or_else(|| conv.id.clone())
    } else {
        conv.name.clone().unwrap_or_else(|| conv.id.clone())
    };

    Conversation {
        id: format!("{}-{}", connection_id, conv.id),
        connection_id: connection_id.to_string(),
        connector: "slack".into(),
        external_id: conv.id.clone(),
        name: Some(name),
        kind,
        last_message_at: None,
        unread_count: None,
        is_muted: false,
        // The raw Slack flags, so live messages are mapped exactly like
        // history ones (`channel_kind`, `is_private`, DM names).
        metadata: serde_json::to_value(conv)
            .ok()
            .map(|flags| serde_json::json!({ "slack": flags })),
    }
}

/// The stored body of a message with files: its text, then what is attached.
pub(crate) fn body_with_files(text: &str, files: &[SlackFile]) -> String {
    let file_descriptions: Vec<String> = files
        .iter()
        .map(|f| {
            let name = f.name.as_deref().or(f.title.as_deref()).unwrap_or("file");
            let icon = match f.mimetype.as_deref() {
                Some(m) if m.starts_with("image/") => "🖼️",
                Some(m) if m.starts_with("video/") => "🎬",
                Some(m) if m.starts_with("audio/") => "🎵",
                _ => "📎",
            };
            format!("{icon} {name}")
        })
        .collect();
    if text.is_empty() {
        file_descriptions.join(", ")
    } else {
        format!("{text}\n{}", file_descriptions.join(", "))
    }
}

pub(crate) fn map_message_cached(
    msg: &SlackMessage,
    conv: &SlackConversation,
    conversation_id: &str,
    connection_id: &str,
    user_cache: &HashMap<String, CachedUser>,
) -> Option<Message> {
    if !super::socket_mode::is_ingestable_subtype(msg.subtype.as_deref()) {
        return None;
    }

    let sender = msg.user.clone().unwrap_or_else(|| "unknown".into());
    let cached = user_cache.get(&sender);
    let sender_name = cached
        .map(|u| u.name.clone())
        .unwrap_or_else(|| sender.clone());
    let sender_avatar_url = cached.and_then(|u| u.avatar_url.clone());

    let mut metadata = build_metadata(conv, &msg.reactions, user_cache);
    if let (Some(meta), Some(tts)) = (metadata.as_mut(), msg.thread_ts.as_deref()) {
        meta["thread_ts"] = serde_json::Value::String(tts.to_string());
    }
    if let Some(meta) = metadata.as_mut() {
        super::threads::set_reply_state(meta, msg);
    }
    let edited_at = msg.edited.as_ref().and_then(|e| parse_ts(e.ts.as_deref()?));
    if let (Some(meta), Some(at)) = (metadata.as_mut(), edited_at) {
        meta[EDITED_AT] = at.into();
    }
    // History lists every reaction: none means that they were all removed.
    if let (Some(meta), true) = (metadata.as_mut(), msg.reactions.is_empty()) {
        meta["reactions"] = serde_json::json!([]);
    }
    let text = msg.text.clone().unwrap_or_default();

    let (body, media_type) = if !msg.files.is_empty() {
        if let Some(meta) = metadata.as_mut() {
            let files_json: Vec<serde_json::Value> = msg
                .files
                .iter()
                .map(super::files::file_metadata_entry)
                .collect();
            meta["files"] = serde_json::Value::Array(files_json);
        }

        let mtype = msg.files[0]
            .mimetype
            .as_deref()
            .map(|m| media_type_from_mime(m).to_string());

        (Some(body_with_files(&text, &msg.files)), mtype)
    } else if !msg.attachments.is_empty() && text.is_empty() {
        let fallback: Vec<String> = msg
            .attachments
            .iter()
            .filter_map(|a| {
                a.title
                    .clone()
                    .or_else(|| a.fallback.clone())
                    .or_else(|| a.text.clone())
            })
            .collect();
        if fallback.is_empty() {
            (Some(text), None)
        } else {
            (Some(fallback.join("\n")), None)
        }
    } else {
        (if text.is_empty() { None } else { Some(text) }, None)
    };

    let context_id = msg
        .thread_ts
        .as_ref()
        .map(|thread_ts| super::ids::thread_context_id(connection_id, thread_ts));

    Some(Message {
        id: super::ids::message_row_id(connection_id, &conv.id, &msg.ts),
        conversation_id: conversation_id.to_string(),
        connection_id: connection_id.to_string(),
        connector: "slack".into(),
        external_id: super::ids::message_external_id(&conv.id, &msg.ts),
        sender: sender.clone(),
        sender_name: Some(sender_name),
        sender_avatar_url,
        body,
        timestamp: parse_ts(&msg.ts).unwrap_or(0),
        synced_at: None,
        is_archived: false,
        is_saved: false,
        reply_to_id: msg
            .thread_ts
            .as_ref()
            .map(|ts| super::ids::message_row_id(connection_id, &conv.id, ts)),
        media_type,
        metadata,
        context_id,
        context: None,
        is_from_me: None,
        is_read: None,
        mentions: None,
    })
}

pub(crate) fn build_metadata(
    conv: &SlackConversation,
    reactions: &[SlackReaction],
    user_cache: &HashMap<String, CachedUser>,
) -> Option<serde_json::Value> {
    let kind = if conv.is_im.unwrap_or(false) {
        "dm"
    } else if conv.is_mpim.unwrap_or(false) {
        "group_dm"
    } else if conv.is_group.unwrap_or(false) || conv.is_private.unwrap_or(false) {
        "private_channel"
    } else {
        "channel"
    };

    let channel_name = if conv.is_im.unwrap_or(false) {
        conv.user
            .as_deref()
            .and_then(|uid| user_cache.get(uid).map(|u| u.name.as_str()))
            .or(conv.user.as_deref())
            .unwrap_or(&conv.id)
    } else {
        conv.name.as_deref().unwrap_or(&conv.id)
    };

    let mut meta = serde_json::json!({
        "channel_id": conv.id,
        "channel_name": channel_name,
        "channel_kind": kind,
        "is_private": conv.is_private.unwrap_or(false) || conv.is_im.unwrap_or(false) || conv.is_mpim.unwrap_or(false),
    });

    if !reactions.is_empty() {
        let r: Vec<serde_json::Value> = reactions
            .iter()
            .map(|r| serde_json::json!({"name": r.name, "count": r.count, "users": r.users}))
            .collect();
        meta["reactions"] = serde_json::Value::Array(r);
    }

    Some(meta)
}

/// `media_type` for a file's MIME type, in the vocabulary the other
/// connectors (Telegram, LinkedIn) use: `image`, `video`, `audio`,
/// `document`. The single place Slack maps MIME types.
pub(crate) fn media_type_from_mime(mime: &str) -> &'static str {
    if mime.starts_with("image/") {
        "image"
    } else if mime.starts_with("video/") {
        "video"
    } else if mime.starts_with("audio/") {
        "audio"
    } else {
        "document"
    }
}

pub(crate) fn parse_ts(ts: &str) -> Option<i64> {
    ts.split('.').next()?.parse().ok()
}

pub(crate) const TIME_WINDOW_SECS: i64 = 3600;

/// Assign `context_id` to non-threaded messages using a 1-hour time-window
/// grouping. Messages must be sorted by timestamp ASC before calling.
///
/// `seed` is the group (id, timestamp) of the message stored just before
/// the first one, so consecutive batches (and single live messages) extend
/// the same group; `existing` returns the group a message already has in
/// the database, which it keeps.
pub(crate) fn assign_time_window_context(
    messages: &mut [Message],
    connection_id: &str,
    channel_id: &str,
    seed: Option<(String, i64)>,
    existing: impl Fn(&Message) -> Option<String>,
) {
    let (mut current_group, mut last_ts) = match seed {
        Some((group, ts)) => (Some(group), ts),
        None => (None, 0),
    };

    for msg in messages.iter_mut() {
        if msg.context_id.is_some() {
            last_ts = 0;
            current_group = None;
            continue;
        }

        if let Some(group) = existing(msg) {
            msg.context_id = Some(group.clone());
            current_group = Some(group);
        } else if current_group.is_some() && (msg.timestamp - last_ts) <= TIME_WINDOW_SECS {
            msg.context_id = current_group.clone();
        } else {
            let group_id = format!("{connection_id}-group-{channel_id}-{}", msg.timestamp);
            msg.context_id = Some(group_id.clone());
            current_group = Some(group_id);
        }
        last_ts = msg.timestamp;
    }
}

#[cfg(test)]
mod media_type_tests {
    use super::media_type_from_mime;

    #[test]
    fn mime_types_use_the_shared_vocabulary() {
        assert_eq!(media_type_from_mime("image/png"), "image");
        assert_eq!(media_type_from_mime("video/mp4"), "video");
        assert_eq!(media_type_from_mime("audio/ogg"), "audio");
        assert_eq!(media_type_from_mime("application/pdf"), "document");
    }
}
