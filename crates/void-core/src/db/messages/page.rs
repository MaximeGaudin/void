//! Pages of a conversation addressed by a message instead of a page number,
//! and the messages of one thread.
//!
//! Messages are ordered by `(timestamp, rowid)`: `rowid` breaks the ties of
//! equal timestamps, never changes for a stored message, and ends every index,
//! so a page is one range of `idx_messages_conv_ts` in either direction.

use std::collections::HashMap;

use rusqlite::{params, Connection, OptionalExtension};

use super::super::filter::Filter;
use super::super::row::{self, MESSAGE_COLUMNS};
use super::{count, select_page};
use crate::db::Database;
use crate::error::DbError;
use crate::models::Message;

const OLDEST_FIRST: &str = "timestamp ASC, rowid ASC";
const NEWEST_FIRST: &str = "timestamp DESC, rowid DESC";

/// Which messages of the conversation a page holds. Cursors are message ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageAt<'a> {
    /// The newest messages, after skipping this many of them.
    Newest { skip: i64 },
    /// The messages just before this one.
    Before(&'a str),
    /// The messages just after this one.
    After(&'a str),
    /// This message, with half of the limit on each side.
    Around(&'a str),
}

/// A page, oldest message first.
#[derive(Debug)]
pub struct MessagePage {
    pub messages: Vec<Message>,
    /// Messages of the conversation (within `since` / `until`).
    pub total: i64,
    /// Whether older, and newer, messages than the page exist.
    pub has_older: bool,
    pub has_newer: bool,
}

/// Stored replies of a thread. Its first message and the deleted ones are not
/// counted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StoredReplies {
    pub count: i64,
    pub last_at: i64,
}

/// Position of a message in its conversation.
type Key = (i64, i64);

fn key_of(conn: &Connection, id: &str) -> Result<Option<(String, Key)>, DbError> {
    conn.query_row(
        "SELECT conversation_id, timestamp, rowid FROM messages WHERE id = ?1",
        params![id],
        |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?))),
    )
    .optional()
    .map_err(Into::into)
}

/// The messages of one conversation, within optional times.
struct Scope<'a> {
    conn: &'a Connection,
    conversation_id: &'a str,
    since: Option<i64>,
    until: Option<i64>,
}

impl Scope<'_> {
    fn filter(&self) -> Filter {
        let mut f = Filter::new();
        f.bind(" AND conversation_id = ?", self.conversation_id.to_string())
            .bind_opt(" AND timestamp >= ?", self.since)
            .bind_opt(" AND timestamp <= ?", self.until);
        f
    }

    /// Messages whose key compares to `key` as `op` says (`<`, `<=`, ...).
    fn beside(&self, op: &str, key: Key) -> Filter {
        let mut f = self.filter();
        let (ts, rowid) = (f.param(key.0), f.param(key.1));
        f.raw(&format!(" AND (timestamp, rowid) {op} ({ts}, {rowid})"));
        f
    }

    /// Up to `limit` messages before `key`, oldest first.
    fn before(&self, key: Key, limit: i64) -> Result<Vec<Message>, DbError> {
        let mut found = select_page(self.conn, &self.beside("<", key), NEWEST_FIRST, limit, 0)?;
        found.reverse();
        Ok(found)
    }

    /// Up to `limit` messages after `key`, oldest first.
    fn after(&self, key: Key, limit: i64) -> Result<Vec<Message>, DbError> {
        select_page(self.conn, &self.beside(">", key), OLDEST_FIRST, limit, 0)
    }

    fn any(&self, op: &str, key: Key) -> Result<bool, DbError> {
        let f = self.beside(op, key);
        let sql = format!(
            "SELECT EXISTS (SELECT 1 FROM messages WHERE 1=1{})",
            f.sql()
        );
        Ok(self
            .conn
            .query_row(&sql, f.params().as_slice(), |r| r.get(0))?)
    }

    fn cursor(&self, id: &str) -> Result<Key, DbError> {
        match key_of(self.conn, id)? {
            Some((conversation, key)) if conversation == self.conversation_id => Ok(key),
            Some((conversation, _)) => Err(DbError::Other(format!(
                "message {id} is in the conversation {conversation}, not in {}",
                self.conversation_id
            ))),
            None => Err(DbError::Other(format!(
                "message {id} is not in the store any more (deleted, or older than the \
                 retention): start again from the newest messages"
            ))),
        }
    }
}

impl Database {
    /// One page of the conversation with this exact id. A cursor that is not
    /// stored, or that belongs to another conversation, is an error.
    pub fn page_messages(
        &self,
        conversation_id: &str,
        at: PageAt<'_>,
        limit: i64,
        since: Option<i64>,
        until: Option<i64>,
    ) -> Result<MessagePage, DbError> {
        let guard = self.conn()?;
        // One snapshot: a message that arrives between two of the queries
        // below must not make them disagree.
        let tx = guard.unchecked_transaction()?;
        let scope = Scope {
            conn: &tx,
            conversation_id,
            since,
            until,
        };
        // Where the page would be when it is empty.
        let (messages, empty_at) = match at {
            PageAt::Newest { skip } => {
                let mut found = select_page(&tx, &scope.filter(), NEWEST_FIRST, limit, skip)?;
                found.reverse();
                (found, None)
            }
            PageAt::Before(id) => {
                let key = scope.cursor(id)?;
                (scope.before(key, limit)?, Some(key))
            }
            PageAt::After(id) => {
                let key = scope.cursor(id)?;
                (scope.after(key, limit)?, Some(key))
            }
            PageAt::Around(id) => {
                let key = scope.cursor(id)?;
                let mut found = scope.before(key, limit / 2)?;
                found.extend(super::read::get_exact(&tx, id)?);
                found.extend(scope.after(key, limit - limit / 2)?);
                (found, Some(key))
            }
        };
        let key = |m: &Message| -> Result<Option<Key>, DbError> {
            Ok(key_of(&tx, &m.id)?.map(|(_, key)| key))
        };
        let ends = match (messages.first(), messages.last()) {
            (Some(first), Some(last)) => key(first)?.zip(key(last)?),
            _ => None,
        };
        let total = count(&tx, &scope.filter())?;
        let (has_older, has_newer) = match (ends, empty_at) {
            (Some((first, last)), _) => (scope.any("<", first)?, scope.any(">", last)?),
            // Nothing on that side of the cursor: the cursor and what is behind
            // it are on the other one.
            (None, Some(cursor)) => (
                matches!(at, PageAt::After(_)) && scope.any("<=", cursor)?,
                matches!(at, PageAt::Before(_)) && scope.any(">=", cursor)?,
            ),
            // Skipped past the oldest message.
            (None, None) => (false, total > 0),
        };
        Ok(MessagePage {
            messages,
            total,
            has_older,
            has_newer,
        })
    }

    /// Every message of the conversation that carries `context_id`, plus the
    /// message `root_id`, oldest first.
    pub fn messages_of_context(
        &self,
        conversation_id: &str,
        context_id: &str,
        root_id: &str,
    ) -> Result<Vec<Message>, DbError> {
        let guard = self.conn()?;
        // `+`: look the ids up, do not walk the whole conversation.
        let mut stmt = guard.prepare(&format!(
            "SELECT {MESSAGE_COLUMNS} FROM messages
             WHERE +conversation_id = ?1
               AND id IN (SELECT id FROM messages WHERE context_id = ?2 UNION ALL SELECT ?3)
             ORDER BY {OLDEST_FIRST}"
        ))?;
        let rows = stmt.query_map(
            params![conversation_id, context_id, root_id],
            row::row_to_message,
        )?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// The stored replies of the threads with these `context_id`s, by
    /// `(conversation_id, context_id)`. A thread without any is left out.
    pub fn stored_replies(
        &self,
        context_ids: &[String],
    ) -> Result<HashMap<(String, String), StoredReplies>, DbError> {
        if context_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let ids = serde_json::to_string(context_ids).map_err(|e| DbError::Other(e.to_string()))?;
        let guard = self.conn()?;
        // The first message of a thread has itself as `reply_to_id`.
        let mut stmt = guard.prepare(&format!(
            "SELECT conversation_id, context_id, COUNT(*), MAX(timestamp) FROM messages
             WHERE context_id IN (SELECT value FROM json_each(?1)) AND id IS NOT reply_to_id
               AND {}
             GROUP BY conversation_id, context_id",
            row::not_deleted("messages")
        ))?;
        let rows = stmt.query_map(params![ids], |r| {
            Ok((
                (r.get(0)?, r.get(1)?),
                StoredReplies {
                    count: r.get(2)?,
                    last_at: r.get(3)?,
                },
            ))
        })?;
        rows.collect::<Result<HashMap<_, _>, _>>()
            .map_err(Into::into)
    }
}
