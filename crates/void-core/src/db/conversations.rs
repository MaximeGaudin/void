//! Conversation row operations.

use super::row::CONVERSATION_COLUMNS;
use rusqlite::{params, Connection, OptionalExtension};
use tracing::debug;

use super::filter::Filter;
use super::row;
use super::Database;
use crate::error::DbError;
use crate::models::Conversation;

impl Database {
    /// Insert or update a conversation.
    ///
    /// A connection with `ignore_conversations` patterns (set by the sync
    /// daemon through [`Self::set_ignore_patterns`]) stores a new matching
    /// conversation muted at once, and a rename re-evaluates the flag;
    /// otherwise an existing row keeps its flag. A `None` unread count keeps the
    /// stored one.
    pub fn upsert_conversation(&self, conv: &Conversation) -> Result<(), DbError> {
        let pattern_mute = self.pattern_mute(conv);
        debug!(conversation_id = %conv.id, "upserting conversation");
        self.conn()?.execute(
            "INSERT INTO main.conversations (id, connection_id, connector, external_id, name, kind, last_message_at, unread_count, is_muted, metadata)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(connection_id, external_id) DO UPDATE SET
                is_muted = CASE
                    WHEN ?11 IS NOT NULL AND excluded.name IS NOT conversations.name THEN ?11
                    ELSE conversations.is_muted
                END,
                name = excluded.name,
                connector = excluded.connector,
                kind = excluded.kind,
                last_message_at = COALESCE(excluded.last_message_at, last_message_at),
                unread_count = COALESCE(excluded.unread_count, conversations.unread_count),
                metadata = excluded.metadata",
            params![
                conv.id,
                conv.connection_id,
                conv.connector,
                conv.external_id,
                conv.name,
                conv.kind.to_string(),
                conv.last_message_at,
                conv.unread_count,
                (conv.is_muted || pattern_mute == Some(true)) as i32,
                conv.metadata.as_ref().map(|v| v.to_string()),
                pattern_mute.map(i32::from),
            ],
        )?;
        Ok(())
    }

    /// Record activity in a conversation at `at` (Unix seconds). An older
    /// date than the one known changes nothing.
    pub fn touch_conversation(&self, id: &str, at: i64) -> Result<(), DbError> {
        self.conn()?.execute(
            "UPDATE main.conversations SET last_message_at = ?2
             WHERE id = ?1 AND COALESCE(last_message_at, 0) < ?2",
            params![id, at],
        )?;
        Ok(())
    }

    pub fn list_conversations(
        &self,
        connection_filter: Option<&str>,
        connector_filter: Option<&str>,
        limit: i64,
        include_muted: bool,
    ) -> Result<Vec<Conversation>, DbError> {
        let conn = self.conn()?;
        let f = list_filter(&conn, connection_filter, connector_filter, include_muted)?;
        list_page(&conn, &f, limit, 0)
    }

    /// `unread`: only those with something known to be unread.
    pub fn list_conversations_paginated(
        &self,
        connection_filter: Option<&str>,
        connector_filter: Option<&str>,
        limit: i64,
        offset: i64,
        include_muted: bool,
        unread: bool,
    ) -> Result<(Vec<Conversation>, i64), DbError> {
        let conn = self.conn()?;
        let mut f = list_filter(&conn, connection_filter, connector_filter, include_muted)?;
        if unread {
            // The number may be unknown while a message is known to be unread.
            f.raw(
                " AND (unread_count > 0 OR (unread_count IS NULL AND EXISTS (
                    SELECT 1 FROM messages u
                    WHERE u.conversation_id = conversations.id AND u.is_read = 0)))",
            );
        }
        let rows = list_page(&conn, &f, limit, offset)?;
        let sql = format!("SELECT COUNT(*) FROM conversations WHERE 1=1{}", f.sql());
        let total = conn.query_row(&sql, f.params().as_slice(), |row| row.get(0))?;
        Ok((rows, total))
    }

    pub fn find_conversations_by_name_contains(
        &self,
        name_substring: &str,
        connector_filter: Option<&str>,
    ) -> Result<Vec<Conversation>, DbError> {
        let mut f = Filter::new();
        f.contains(&["name"], Some(name_substring))
            .bind_opt(" AND connector = ?", connector_filter.map(str::to_owned));
        let sql = format!(
            "SELECT {CONVERSATION_COLUMNS} FROM conversations WHERE 1=1{}
             ORDER BY last_message_at DESC LIMIT 10",
            f.sql()
        );
        let conn = self.conn()?;
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(f.params().as_slice(), row::row_to_conversation)?;
        rows.collect::<Result<_, _>>().map_err(Into::into)
    }

    /// Conversations of a connector with exactly this name, the most recently
    /// active first.
    pub fn find_conversations_named(
        &self,
        name: &str,
        connector: &str,
    ) -> Result<Vec<Conversation>, DbError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {CONVERSATION_COLUMNS} FROM conversations
             WHERE name = ?1 AND connector = ?2 ORDER BY last_message_at DESC, id"
        ))?;
        let rows = stmt.query_map(params![name, connector], row::row_to_conversation)?;
        rows.collect::<Result<_, _>>().map_err(Into::into)
    }

    pub fn find_conversation_by_connector_external_id(
        &self,
        connector: &str,
        external_id: &str,
    ) -> Result<Option<Conversation>, DbError> {
        self.conn()?
            .query_row(
                &format!(
                    "SELECT {CONVERSATION_COLUMNS}
                 FROM conversations WHERE connector = ?1 AND external_id = ?2 LIMIT 1"
                ),
                params![connector, external_id],
                row::row_to_conversation,
            )
            .optional()
            .map_err(Into::into)
    }

    /// The conversation of a connection with this connector-side id.
    pub fn find_connection_conversation(
        &self,
        connection_id: &str,
        external_id: &str,
    ) -> Result<Option<Conversation>, DbError> {
        self.conn()?
            .query_row(
                &format!(
                    "SELECT {CONVERSATION_COLUMNS}
                 FROM conversations WHERE connection_id = ?1 AND external_id = ?2 LIMIT 1"
                ),
                params![connection_id, external_id],
                row::row_to_conversation,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn get_conversation(&self, id: &str) -> Result<Option<Conversation>, DbError> {
        get(&*self.conn()?, id)
    }

    pub fn list_muted_conversations(&self) -> Result<Vec<Conversation>, DbError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {CONVERSATION_COLUMNS}
             FROM conversations WHERE is_muted = 1"
        ))?;
        let rows = stmt.query_map([], row::row_to_conversation)?;
        rows.collect::<Result<_, _>>().map_err(Into::into)
    }

    /// Merge conversation `from` into `into`: move every message (and
    /// snooze), fold its unread count, last activity and mute into `into`,
    /// then delete `from`. One transaction. Returns whether anything was merged
    /// (a no-op when either conversation does not exist).
    pub fn merge_conversation(&self, from: &str, into: &str) -> Result<bool, DbError> {
        let conn = self.conn()?;
        let (Some(former), Some(kept)) = (get(&conn, from)?, get(&conn, into)?) else {
            return Ok(false);
        };
        if from == into {
            return Ok(false);
        }
        super::in_immediate_tx(&conn, |conn| {
            conn.execute(
                "UPDATE messages SET conversation_id = ?2 WHERE conversation_id = ?1",
                params![from, into],
            )?;
            conn.execute(
                "UPDATE snoozes SET conversation_id = ?2 WHERE conversation_id = ?1",
                params![from, into],
            )?;
            conn.execute(
                "UPDATE scheduled_messages SET conversation_id = ?2 WHERE conversation_id = ?1",
                params![from, into],
            )?;
            conn.execute(
                "UPDATE conversations SET
                    is_muted = MAX(is_muted, (SELECT is_muted FROM conversations WHERE id = ?1)),
                    last_message_at = MAX(COALESCE(last_message_at, 0),
                        COALESCE((SELECT last_message_at FROM conversations WHERE id = ?1), 0))
                 WHERE id = ?2",
                params![from, into],
            )?;
            super::read_state::merged(conn, from, into)?;
            conn.execute("DELETE FROM conversations WHERE id = ?1", params![from])?;
            // `ignore_conversations` in config.toml still names `from`.
            conn.execute(
                "INSERT OR REPLACE INTO sync_state (connection_id, key, value) VALUES (?1, ?2, ?3)",
                params![
                    super::mute_sync::merged_namespace(&kept.connection_id),
                    kept.external_id,
                    former.external_id
                ],
            )?;
            super::changes::log_reset(conn, Some(&kept.connection_id))?;
            Ok(true)
        })
    }

    /// Move one message, with its snooze, to another conversation of the
    /// store. The message keeps its id and its archived and saved state.
    /// Returns `false` when the message or the target does not exist.
    pub fn move_message(&self, message_id: &str, into: &str) -> Result<bool, DbError> {
        super::in_immediate_tx(&*self.conn()?, |conn| {
            if get(conn, into)?.is_none() {
                return Ok(false);
            }
            super::read_state::moved(conn, message_id, into)?;
            let moved = conn.execute(
                "UPDATE messages SET conversation_id = ?2 WHERE id = ?1",
                params![message_id, into],
            )?;
            conn.execute(
                "UPDATE snoozes SET conversation_id = ?2 WHERE message_id = ?1",
                params![message_id, into],
            )?;
            Ok(moved > 0)
        })
    }

    /// Set (or remove, with `None`) `avatar_url` in a conversation's metadata.
    /// Returns whether something changed.
    pub fn set_conversation_avatar(&self, id: &str, url: Option<&str>) -> Result<bool, DbError> {
        super::in_immediate_tx(&*self.conn()?, |conn| {
            let Some(conv) = get(conn, id)? else {
                return Ok(false);
            };
            let known = conv.metadata.as_ref().and_then(|m| m.get("avatar_url"));
            if known.and_then(|v| v.as_str()) == url {
                return Ok(false);
            }
            let mut fields = match conv.metadata {
                Some(serde_json::Value::Object(fields)) => fields,
                _ => serde_json::Map::new(),
            };
            match url {
                Some(url) => fields.insert("avatar_url".into(), url.into()),
                None => fields.remove("avatar_url"),
            };
            conn.execute(
                "UPDATE conversations SET metadata = ?2 WHERE id = ?1",
                params![id, serde_json::Value::Object(fields).to_string()],
            )?;
            Ok(true)
        })
    }

    /// Delete a conversation that holds no message. Returns whether it was
    /// deleted.
    pub fn delete_empty_conversation(&self, id: &str) -> Result<bool, DbError> {
        super::in_immediate_tx(&*self.conn()?, |conn| {
            let connection: Option<String> = conn
                .query_row(
                    "DELETE FROM conversations WHERE id = ?1
                     AND NOT EXISTS (SELECT 1 FROM messages WHERE conversation_id = ?1)
                     RETURNING connection_id",
                    params![id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(connection) = &connection {
                super::changes::log_reset(conn, Some(connection))?;
            }
            Ok(connection.is_some())
        })
    }

    /// Number of conversations (muted included), without loading them.
    pub fn count_conversations(&self) -> Result<i64, DbError> {
        Ok(self
            .conn()?
            .query_row("SELECT COUNT(*) FROM conversations", [], |r| r.get(0))?)
    }
}

fn list_filter(
    conn: &Connection,
    connection_filter: Option<&str>,
    connector_filter: Option<&str>,
    include_muted: bool,
) -> Result<Filter, DbError> {
    let mut f = Filter::new();
    if !include_muted {
        f.raw(" AND is_muted = 0");
    }
    f.connection(conn, "connection_id", connection_filter)?
        .bind_opt(" AND connector = ?", connector_filter.map(str::to_owned));
    Ok(f)
}

fn list_page(
    conn: &Connection,
    f: &Filter,
    limit: i64,
    offset: i64,
) -> Result<Vec<Conversation>, DbError> {
    let (tail, params) = f.page("last_message_at DESC NULLS LAST", &limit, &offset);
    let sql = format!(
        "SELECT {CONVERSATION_COLUMNS} FROM conversations WHERE 1=1{}{tail}",
        f.sql()
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params.as_slice(), row::row_to_conversation)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

fn get(conn: &Connection, id: &str) -> Result<Option<Conversation>, DbError> {
    conn.query_row(
        &format!(
            "SELECT {CONVERSATION_COLUMNS}
         FROM conversations WHERE id = ?1"
        ),
        params![id],
        row::row_to_conversation,
    )
    .optional()
    .map_err(Into::into)
}
