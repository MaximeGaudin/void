//! Row conversion helpers for database queries.

/// Columns read by [`row_to_message`], in its index order. Every message
/// `SELECT` uses this list so the mapping cannot drift.
pub(super) const MESSAGE_COLUMNS: &str = "id, conversation_id, connection_id, connector, external_id, sender, sender_name, sender_avatar_url, body, timestamp, synced_at, is_archived, reply_to_id, media_type, metadata, context_id, is_saved, is_from_me, is_read";

/// [`MESSAGE_COLUMNS`] qualified with the `m.` alias, for joins.
pub(super) const MESSAGE_COLUMNS_M: &str = "m.id, m.conversation_id, m.connection_id, m.connector, m.external_id, m.sender, m.sender_name, m.sender_avatar_url, m.body, m.timestamp, m.synced_at, m.is_archived, m.reply_to_id, m.media_type, m.metadata, m.context_id, m.is_saved, m.is_from_me, m.is_read";

/// Columns read by [`row_to_conversation`], in its index order.
pub(super) const CONVERSATION_COLUMNS: &str = "id, connection_id, connector, external_id, name, kind, last_message_at, unread_count, is_muted, metadata";

/// SQL condition: the row `table` is not a tombstone (see `message_changes`).
/// `body` comes first: it spares reading the metadata of nearly every row.
pub(super) fn not_deleted(table: &str) -> String {
    format!(
        "NOT ({table}.body IS NULL AND COALESCE(json_type(CASE WHEN json_valid({table}.metadata) \
         THEN {table}.metadata END, '$.deleted_at') = 'integer', 0))"
    )
}

use rusqlite::Row;

use crate::models::{CalendarEvent, Conversation, ConversationKind, Message};

pub(crate) fn parse_kind(s: &str) -> ConversationKind {
    match s {
        "dm" => ConversationKind::Dm,
        "group" => ConversationKind::Group,
        "channel" => ConversationKind::Channel,
        "thread" => ConversationKind::Thread,
        "self" => ConversationKind::SelfChat,
        _ => ConversationKind::Dm,
    }
}

pub(crate) fn parse_json_opt(s: Option<String>) -> Option<serde_json::Value> {
    s.and_then(|v| serde_json::from_str(&v).ok())
}

pub(crate) fn row_to_conversation(row: &Row) -> rusqlite::Result<Conversation> {
    Ok(Conversation {
        id: row.get(0)?,
        connection_id: row.get(1)?,
        connector: row.get(2)?,
        external_id: row.get(3)?,
        name: row.get(4)?,
        kind: parse_kind(&row.get::<_, String>(5)?),
        last_message_at: row.get(6)?,
        unread_count: row.get(7)?,
        is_muted: row.get::<_, i32>(8)? != 0,
        metadata: parse_json_opt(row.get(9)?),
    })
}

pub(crate) fn row_to_message(row: &Row) -> rusqlite::Result<Message> {
    let is_from_me: Option<bool> = row.get(17)?;
    let is_read: Option<bool> = row.get(18)?;
    Ok(Message {
        id: row.get(0)?,
        conversation_id: row.get(1)?,
        connection_id: row.get(2)?,
        connector: row.get(3)?,
        external_id: row.get(4)?,
        sender: row.get(5)?,
        sender_name: row.get(6)?,
        sender_avatar_url: row.get(7)?,
        body: row.get(8)?,
        timestamp: row.get(9)?,
        synced_at: row.get(10)?,
        is_archived: row.get::<_, i32>(11)? != 0,
        reply_to_id: row.get(12)?,
        media_type: row.get(13)?,
        metadata: parse_json_opt(row.get(14)?),
        context_id: row.get(15)?,
        context: None,
        is_saved: row.get::<_, i32>(16)? != 0,
        is_from_me,
        is_read: is_read.or((is_from_me == Some(true)).then_some(true)),
        mentions: None,
    })
}

pub(crate) fn row_to_event(row: &Row) -> rusqlite::Result<CalendarEvent> {
    Ok(CalendarEvent {
        id: row.get(0)?,
        connection_id: row.get(1)?,
        connector: row.get(2)?,
        external_id: row.get(3)?,
        title: row.get(4)?,
        description: row.get(5)?,
        location: row.get(6)?,
        start_at: row.get(7)?,
        end_at: row.get(8)?,
        all_day: row.get::<_, i32>(9)? != 0,
        attendees: parse_json_opt(row.get(10)?),
        status: row.get(11)?,
        calendar_name: row.get(12)?,
        meet_link: row.get(13)?,
        metadata: parse_json_opt(row.get(14)?),
    })
}
