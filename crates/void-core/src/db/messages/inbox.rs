use std::collections::{HashMap, HashSet};

use rusqlite::{params, Connection};
use tracing::debug;

use super::super::row;
use crate::error::DbError;
use crate::models::Message;

/// Most messages attached as `context` to one inbox row.
pub const CONTEXT_LIMIT: i64 = 50;

const COLUMNS: &str = "id, conversation_id, connection_id, connector, external_id, sender, sender_name, sender_avatar_url, body, timestamp, synced_at, is_archived, reply_to_id, media_type, metadata, context_id, is_saved";

/// Attach to each message the newest [`CONTEXT_LIMIT`] messages of its context
/// group (oldest first), when the group has more than one message.
///
/// All groups are fetched with one statement.
pub fn enrich_with_context(conn: &Connection, messages: &mut [Message]) -> Result<(), DbError> {
    let context_ids: HashSet<&str> = messages
        .iter()
        .filter_map(|m| m.context_id.as_deref())
        .collect();

    if context_ids.is_empty() {
        return Ok(());
    }

    let ids_json = serde_json::to_string(&context_ids.iter().collect::<Vec<_>>())
        .map_err(|e| DbError::Other(e.to_string()))?;
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM (
             SELECT {COLUMNS}, ROW_NUMBER() OVER (
                 PARTITION BY context_id ORDER BY timestamp DESC, id DESC
             ) AS rn
             FROM messages
             WHERE context_id IN (SELECT value FROM json_each(?1))
         )
         WHERE rn <= ?2
         ORDER BY context_id, timestamp ASC, id ASC"
    ))?;
    let mut context_map: HashMap<String, Vec<Message>> = HashMap::new();
    let rows = stmt.query_map(params![ids_json, CONTEXT_LIMIT], row::row_to_message)?;
    for row in rows {
        let msg = row?;
        if let Some(ctx) = msg.context_id.clone() {
            context_map.entry(ctx).or_default().push(msg);
        }
    }

    for msg in messages.iter_mut() {
        if let Some(ctx_id) = &msg.context_id {
            if let Some(ctx_messages) = context_map.get(ctx_id) {
                if ctx_messages.len() > 1 {
                    msg.context = Some(ctx_messages.clone());
                }
            }
        }
    }

    Ok(())
}

/// Reconcile `is_archived` for a connection: messages whose external_id is in
/// `inbox_external_ids` get `is_archived = 0`, all others get `is_archived = 1`.
pub fn reconcile_inbox(
    conn: &Connection,
    connection_id: &str,
    connector: &str,
    inbox_external_ids: &HashSet<String>,
) -> Result<(usize, usize), DbError> {
    let mut stmt = conn.prepare(
        "SELECT external_id, is_archived FROM messages WHERE connection_id = ?1 AND connector = ?2",
    )?;
    let rows: Vec<(String, bool)> = stmt
        .query_map(params![connection_id, connector], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i32>(1)? != 0))
        })?
        .collect::<Result<_, _>>()?;

    let mut unarchived = 0usize;
    let mut archived = 0usize;

    let mut mark_stmt = conn.prepare(
        "UPDATE messages SET is_archived = ?3 WHERE connection_id = ?1 AND external_id = ?2",
    )?;

    for (ext_id, was_archived) in &rows {
        let should_archive = !inbox_external_ids.contains(ext_id);
        if should_archive != *was_archived {
            mark_stmt.execute(params![connection_id, ext_id, should_archive as i32])?;
            if should_archive {
                archived += 1;
            } else {
                unarchived += 1;
            }
        }
    }

    Ok((unarchived, archived))
}

/// Reconcile `is_archived` at conversation level: every message of a
/// conversation in `inbox_conversation_ids` gets `is_archived = 0`, every other
/// message of the connection gets `is_archived = 1`.
///
/// Gmail keeps a thread in the inbox as long as one of its messages carries
/// the `INBOX` label, so archive state follows the thread, not the message.
pub fn reconcile_inbox_conversations(
    conn: &Connection,
    connection_id: &str,
    connector: &str,
    inbox_conversation_ids: &HashSet<String>,
) -> Result<(usize, usize), DbError> {
    let mut stmt = conn.prepare(
        "SELECT id, conversation_id, is_archived FROM messages WHERE connection_id = ?1 AND connector = ?2",
    )?;
    let rows: Vec<(String, String, bool)> = stmt
        .query_map(params![connection_id, connector], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get::<_, i32>(2)? != 0))
        })?
        .collect::<Result<_, _>>()?;

    let mut unarchived = 0usize;
    let mut archived = 0usize;
    let mut mark_stmt = conn.prepare("UPDATE messages SET is_archived = ?2 WHERE id = ?1")?;

    for (id, conv_id, was_archived) in &rows {
        let should_archive = !inbox_conversation_ids.contains(conv_id);
        if should_archive != *was_archived {
            mark_stmt.execute(params![id, should_archive as i32])?;
            if should_archive {
                archived += 1;
            } else {
                unarchived += 1;
            }
        }
    }

    Ok((unarchived, archived))
}

/// Set `is_archived` on every message of a conversation. Returns the number of
/// rows whose state changed.
pub fn set_conversation_archived(
    conn: &Connection,
    conversation_id: &str,
    archived: bool,
) -> Result<usize, DbError> {
    let updated = conn.execute(
        "UPDATE messages SET is_archived = ?2 WHERE conversation_id = ?1 AND is_archived != ?2",
        params![conversation_id, archived as i32],
    )?;
    debug!(
        conversation_id,
        archived, updated, "set conversation archive state"
    );
    Ok(updated)
}

/// Find messages that have files with `url_private` but no `local_path` yet.
pub fn messages_pending_file_download(
    conn: &Connection,
    connection_id: &str,
    connector: &str,
    limit: i64,
) -> Result<Vec<Message>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT id, conversation_id, connection_id, connector, external_id, sender, sender_name, sender_avatar_url, body, timestamp, synced_at, is_archived, reply_to_id, media_type, metadata, context_id, is_saved
         FROM messages
         WHERE connection_id = ?1 AND connector = ?2
           AND metadata LIKE '%url_private%'
           AND metadata NOT LIKE '%local_path%'
           AND metadata NOT LIKE '%download_skipped%'
         ORDER BY timestamp DESC
         LIMIT ?3",
    )?;
    let rows = stmt.query_map(
        params![connection_id, connector, limit],
        row::row_to_message,
    )?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

/// Bulk-set `sender_avatar_url` for messages that don't have one yet.
/// Takes a map of sender_id → avatar_url and updates all matching messages
/// within the given connection/connector in a single transaction.
pub fn backfill_avatar_urls(
    conn: &Connection,
    connection_id: &str,
    connector: &str,
    avatars: &HashMap<String, String>,
) -> Result<usize, DbError> {
    let mut stmt = conn.prepare(
        "UPDATE messages SET sender_avatar_url = ?1
         WHERE connection_id = ?2 AND connector = ?3 AND sender = ?4
           AND sender_avatar_url IS NULL",
    )?;
    let mut total = 0usize;
    for (sender, avatar_url) in avatars {
        let updated = stmt.execute(params![avatar_url, connection_id, connector, sender])?;
        total += updated;
    }
    debug!(
        connection_id,
        connector,
        updated = total,
        "backfilled avatar URLs"
    );
    Ok(total)
}

/// Return distinct sender IDs that have no `sender_avatar_url` for the given connection/connector.
pub fn senders_missing_avatar(
    conn: &Connection,
    connection_id: &str,
    connector: &str,
) -> Result<Vec<String>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT sender FROM messages
         WHERE connection_id = ?1 AND connector = ?2 AND sender_avatar_url IS NULL",
    )?;
    let rows = stmt.query_map(params![connection_id, connector], |row| row.get(0))?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}
