use super::super::row::MESSAGE_COLUMNS;
use std::collections::{HashMap, HashSet};

use rusqlite::{params, Connection};
use tracing::debug;

use super::super::row;
use crate::db::Database;
use crate::error::DbError;
use crate::models::Message;

/// Most messages attached as `context` to one inbox row.
pub const CONTEXT_LIMIT: i64 = 50;

impl Database {
    /// Attach to each message the newest [`CONTEXT_LIMIT`] messages of its context
    /// group (oldest first), when the group has more than one message.
    ///
    /// All groups are fetched with one statement.
    pub fn enrich_with_context(&self, messages: &mut [Message]) -> Result<(), DbError> {
        let guard = self.conn()?;
        let conn: &Connection = &guard;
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
            "SELECT {MESSAGE_COLUMNS} FROM (
             SELECT {MESSAGE_COLUMNS}, ROW_NUMBER() OVER (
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

    /// Reconcile `is_archived` at conversation level: every message of a
    /// conversation in `inbox_conversation_ids` gets `is_archived = 0`, every other
    /// message of the connection gets `is_archived = 1`.
    ///
    /// Gmail keeps a thread in the inbox as long as one of its messages carries
    /// the `INBOX` label, so archive state follows the thread, not the message.
    pub fn reconcile_inbox_conversations(
        &self,
        connection_id: &str,
        connector: &str,
        inbox_conversation_ids: &HashSet<String>,
    ) -> Result<(usize, usize), DbError> {
        super::super::in_immediate_tx(&*self.conn()?, |conn| {
            let (unarchived, archived) = super::reconcile_flag(
                conn,
                connection_id,
                connector,
                super::ReconcileFlag::Archived,
                inbox_conversation_ids,
            )?;
            Ok((unarchived, archived))
        })
    }

    /// Set `is_archived` on every message of a conversation. Returns the number of
    /// rows whose state changed.
    pub fn set_conversation_archived(
        &self,
        conversation_id: &str,
        archived: bool,
    ) -> Result<usize, DbError> {
        let guard = self.conn()?;
        let conn: &Connection = &guard;
        let updated = conn.execute(
            "UPDATE main.messages SET is_archived = ?2 WHERE conversation_id = ?1 AND is_archived != ?2",
            params![conversation_id, archived as i32],
        )?;
        debug!(
            conversation_id,
            archived, updated, "set conversation archive state"
        );
        Ok(updated)
    }

    /// Find messages with at least one file that has `url_private` but neither a
    /// `local_path` nor `download_skipped` yet (checked per file, so a message whose
    /// second file failed to download is retried).
    pub fn messages_pending_file_download(
        &self,
        connection_id: &str,
        connector: &str,
        limit: i64,
    ) -> Result<Vec<Message>, DbError> {
        let guard = self.conn()?;
        let conn: &Connection = &guard;
        let mut stmt = conn.prepare(&format!(
            "SELECT {MESSAGE_COLUMNS}
         FROM messages
         WHERE connection_id = ?1 AND connector = ?2
           AND metadata LIKE '%url_private%'
           AND EXISTS (
               SELECT 1 FROM json_each(
                   CASE WHEN json_valid(messages.metadata) THEN messages.metadata ELSE '{{}}' END,
                   '$.files'
               ) f
               WHERE json_extract(f.value, '$.url_private') IS NOT NULL
                 AND json_extract(f.value, '$.local_path') IS NULL
                 AND json_extract(f.value, '$.download_skipped') IS NULL
           )
         ORDER BY timestamp DESC
         LIMIT ?3"
        ))?;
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
        &self,
        connection_id: &str,
        connector: &str,
        avatars: &HashMap<String, String>,
    ) -> Result<usize, DbError> {
        let guard = self.conn()?;
        let conn: &Connection = &guard;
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
        &self,
        connection_id: &str,
        connector: &str,
    ) -> Result<Vec<String>, DbError> {
        let guard = self.conn()?;
        let conn: &Connection = &guard;
        let mut stmt = conn.prepare(
            "SELECT DISTINCT sender FROM messages
         WHERE connection_id = ?1 AND connector = ?2 AND sender_avatar_url IS NULL",
        )?;
        let rows = stmt.query_map(params![connection_id, connector], |row| row.get(0))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }
}
