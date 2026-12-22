use rusqlite::{params, Connection, OptionalExtension};
use tracing::debug;

use crate::error::DbError;
use crate::models::Message;

pub fn message_exists(
    conn: &Connection,
    connection_id: &str,
    external_id: &str,
) -> Result<bool, DbError> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM messages WHERE connection_id = ?1 AND external_id = ?2",
            params![connection_id, external_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Insert or update a message. Returns `true` if the row was newly inserted.
///
/// Newness comes from the write itself: the `INSERT ... DO NOTHING` changes one
/// row only when no message with this `(connection_id, external_id)` exists, so
/// a failed read can no longer pass an old message off as new (which fired
/// hooks twice), and two processes storing the same message see `true` once.
pub fn upsert_row(conn: &Connection, msg: &Message) -> Result<bool, DbError> {
    debug!(message_id = %msg.id, "upserting message");
    let now = chrono::Utc::now().timestamp();
    let metadata = msg.metadata.as_ref().map(|v| v.to_string());
    let inserted = conn.execute(
        "INSERT INTO messages (id, conversation_id, connection_id, connector, external_id, sender, sender_name, sender_avatar_url, body, timestamp, synced_at, is_archived, is_saved, reply_to_id, media_type, metadata, context_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
         ON CONFLICT(connection_id, external_id) DO NOTHING",
        params![
            msg.id,
            msg.conversation_id,
            msg.connection_id,
            msg.connector,
            msg.external_id,
            msg.sender,
            msg.sender_name,
            msg.sender_avatar_url,
            msg.body,
            msg.timestamp,
            msg.synced_at.unwrap_or(now),
            msg.is_archived as i32,
            msg.is_saved as i32,
            msg.reply_to_id,
            msg.media_type,
            metadata,
            msg.context_id,
        ],
    )?;
    if inserted > 0 {
        return Ok(true);
    }
    conn.execute(
        "UPDATE messages SET
            body = ?3,
            connector = ?4,
            sender_name = ?5,
            sender_avatar_url = COALESCE(?6, sender_avatar_url),
            media_type = ?7,
            metadata = ?8,
            context_id = COALESCE(?9, context_id)
         WHERE connection_id = ?1 AND external_id = ?2",
        params![
            msg.connection_id,
            msg.external_id,
            msg.body,
            msg.connector,
            msg.sender_name,
            msg.sender_avatar_url,
            msg.media_type,
            metadata,
            msg.context_id,
        ],
    )?;
    Ok(false)
}
