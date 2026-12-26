use super::super::row::MESSAGE_COLUMNS;
use rusqlite::{params, Connection, OptionalExtension};
use tracing::debug;

use super::super::filter::Filter;
use super::super::row;
use crate::db::{identity, Database};
use crate::error::DbError;
use crate::models::{is_deleted, Message, Snooze};
use crate::reactions::ReactionChange;

/// Value of `messages.archive_batch` for the rows one call archives, so that
/// unarchiving one of them restores the same ones.
fn new_batch_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// `sync_state` key of a connection whose stored messages went through
/// [`Database::file_own_messages`].
const OWN_FILED_KEY: &str = "own_messages_filed";

/// Whether a message is the user's, and so does not ask for their attention.
/// A note to self does: it is a reminder. Nor does it apply to Gmail, whose
/// inbox is the one of the service.
pub(super) fn is_own_to_file(
    conn: &Connection,
    msg: &Message,
    is_from_me: Option<bool>,
) -> Result<bool, DbError> {
    Ok(is_from_me == Some(true)
        && msg.connector != "gmail"
        && identity::is_self_chat(conn, &msg.conversation_id)? != Some(true))
}

/// SQL condition: a message of someone else is in the inbox, in the context
/// group `context` (an SQL expression). A message without context is archived
/// alone, so nothing waits next to it.
fn others_wait_clause(context: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM main.messages o
                 WHERE o.context_id = {context} AND o.is_archived = 0
                   AND o.is_from_me IS NOT 1 AND {})",
        row::not_deleted("o")
    )
}

/// Whether the inbox holds a message of someone else in the group of `msg`.
/// `void archive` on that one then takes `msg` along.
pub(super) fn others_wait(conn: &Connection, msg: &Message) -> Result<bool, DbError> {
    Ok(conn
        .prepare_cached(&format!("SELECT {}", others_wait_clause("?1")))?
        .query_row(params![msg.context_id], |row| row.get(0))?)
}

fn bulk_archive_before_in_tx(
    conn: &Connection,
    before_ts: i64,
    connector_filter: Option<&str>,
) -> Result<Vec<Message>, DbError> {
    let mut f = Filter::new();
    f.bind(
        " AND is_archived = 0 AND timestamp < ? AND synced_at < ?",
        before_ts,
    )
    .bind_opt(" AND connector = ?", connector_filter.map(str::to_owned));
    let messages: Vec<Message> = conn
        .prepare(&format!(
            "SELECT {MESSAGE_COLUMNS} FROM messages WHERE 1=1{}",
            f.sql()
        ))?
        .query_map(f.params().as_slice(), row::row_to_message)?
        .collect::<Result<_, _>>()?;
    let filter = f.sql().to_owned();
    let batch = f.param(new_batch_id());
    conn.execute(
        &format!(
            "UPDATE main.messages SET is_archived = 1, archive_batch = {batch}
             WHERE id IN (SELECT id FROM messages WHERE 1=1{filter})"
        ),
        f.params().as_slice(),
    )?;

    debug!(
        count = messages.len(),
        "bulk archived messages before cutoff"
    );
    Ok(messages)
}

pub(in crate::db) fn archive_with_context_in_tx(
    conn: &Connection,
    id: &str,
) -> Result<Vec<Message>, DbError> {
    let Some(msg) = super::read::get_exact(conn, id)? else {
        return Ok(Vec::new());
    };

    // Static clauses; the value always travels as a bound parameter.
    let (where_clause, param): (&str, &str) = match msg.context_id.as_deref() {
        Some(ctx) => ("context_id = ?1", ctx),
        None if msg.is_archived => return Ok(Vec::new()),
        None => ("id = ?1", msg.id.as_str()),
    };

    let mut stmt = conn.prepare(&format!(
        "SELECT {MESSAGE_COLUMNS}
         FROM messages WHERE {where_clause} AND is_archived = 0"
    ))?;
    let to_archive: Vec<Message> = stmt
        .query_map(params![param], row::row_to_message)?
        .collect::<Result<_, _>>()?;
    drop(stmt);

    if to_archive.is_empty() {
        return Ok(Vec::new());
    }

    // The named message joins the batch even when it was already archived:
    // unarchiving it then restores what this call archived.
    conn.execute(
        &format!(
            "UPDATE main.messages SET is_archived = 1, archive_batch = ?2
             WHERE id = ?3
                OR id IN (SELECT id FROM messages WHERE {where_clause} AND is_archived = 0)"
        ),
        params![param, new_batch_id(), msg.id],
    )?;

    match msg.context_id.as_deref() {
        Some(ctx) => debug!(
            message_id = %id,
            context_id = %ctx,
            count = to_archive.len(),
            "archived message context group"
        ),
        None => debug!(message_id = %id, "archived single message (no context)"),
    }

    Ok(to_archive)
}

/// Rows to restore with `id`, see [`Database::unarchive_message_with_context`].
fn unarchive_with_context_in_tx(conn: &Connection, id: &str) -> Result<Vec<Message>, DbError> {
    let Some(msg) = super::read::get_exact(conn, id)?.filter(|m| m.is_archived) else {
        return Ok(Vec::new());
    };
    let batch: Option<String> = conn.query_row(
        "SELECT archive_batch FROM messages WHERE id = ?1",
        params![id],
        |row| row.get(0),
    )?;
    // ?1 context (may be NULL), ?2 message id, ?3 batch (NULL when unknown),
    // ?4 whether the whole context comes back.
    let restored = "is_archived = 1
        AND (id = ?2 OR (context_id = ?1 AND (?4 OR archive_batch IS ?3)))";
    let args = params![msg.context_id, msg.id, batch, msg.connector == "gmail"];
    let messages: Vec<Message> = conn
        .prepare(&format!(
            "SELECT {MESSAGE_COLUMNS} FROM messages WHERE {restored}"
        ))?
        .query_map(args, row::row_to_message)?
        .collect::<Result<_, _>>()?;
    conn.execute(
        &format!(
            "UPDATE main.messages SET is_archived = 0
             WHERE id IN (SELECT id FROM messages WHERE {restored})"
        ),
        args,
    )?;
    // Back in the inbox: the snooze that hid the group is over.
    conn.execute(
        "DELETE FROM main.snoozes WHERE group_key = ?1 AND resurfaced_at IS NULL",
        params![Snooze::group_key_for(&msg.id, msg.context_id.as_deref())],
    )?;
    debug!(message_id = %id, count = messages.len(), "unarchived message");
    Ok(messages)
}

impl Database {
    /// Archive all unarchived messages with `timestamp < before_ts`, optionally
    /// filtered by connector type. Returns the affected messages (pre-update) so
    /// callers can clean up cached files.
    pub fn bulk_archive_before(
        &self,
        before_ts: i64,
        connector_filter: Option<&str>,
    ) -> Result<Vec<Message>, DbError> {
        let guard = self.conn()?;
        let conn: &Connection = &guard;
        // One IMMEDIATE transaction: rows inserted by another process between the
        // SELECT and the UPDATE would be archived without being returned.
        super::super::in_immediate_tx(conn, |conn| {
            bulk_archive_before_in_tx(conn, before_ts, connector_filter)
        })
    }

    /// Archive a message and every sibling sharing its `context_id` (Slack thread /
    /// time-window group, Gmail thread, …). Inbox dedup shows one row per context, so
    /// archiving only the visible id leaves older siblings to reappear as the next
    /// representative (GitHub issue #67).
    ///
    /// Messages with no `context_id` are archived alone. Returns the rows that were
    /// newly marked archived (for cache cleanup); an already-archived message yields
    /// an empty vector. Select and update run in one transaction so a concurrent
    /// insert into the same context cannot be archived without being reported.
    pub fn mark_message_archived_with_context(&self, id: &str) -> Result<Vec<Message>, DbError> {
        let guard = self.conn()?;
        let conn: &Connection = &guard;
        super::super::in_immediate_tx(conn, |conn| archive_with_context_in_tx(conn, id))
    }

    /// Undo [`Self::mark_message_archived_with_context`]: put the message back
    /// in the inbox with the siblings archived by the same call, and end the
    /// active snooze of the group. Siblings archived by an earlier call stay
    /// archived. Rows whose batch is unknown (archived before schema v18, or
    /// first stored as archived) count as one batch.
    ///
    /// Gmail keeps a whole thread in the inbox once one of its messages is
    /// there, and the sync mirrors that: all of the thread comes back at once.
    ///
    /// Returns the restored rows, none when the message is not archived.
    pub fn unarchive_message_with_context(&self, id: &str) -> Result<Vec<Message>, DbError> {
        let guard = self.conn()?;
        let conn: &Connection = &guard;
        super::super::in_immediate_tx(conn, |conn| unarchive_with_context_in_tx(conn, id))
    }

    /// Archive, once per connection, the user's own messages that earlier
    /// versions left in the inbox with no message of someone else next to them.
    /// One that the user put back there (`unarchive`, or the end of a snooze)
    /// stays: it has an `archive_batch`. So does one in a chat that may be the
    /// notes to self. Returns the number archived.
    pub fn file_own_messages(&self, connection_id: &str) -> Result<usize, DbError> {
        super::super::in_immediate_tx(&*self.conn()?, |conn| {
            let first = conn.execute(
                "INSERT INTO main.sync_state (connection_id, key, value) VALUES (?1, ?2, '1')
                 ON CONFLICT(connection_id, key) DO NOTHING",
                params![connection_id, OWN_FILED_KEY],
            )?;
            if first == 0 {
                return Ok(0);
            }
            let alone = format!(
                "connection_id = ?1 AND connector != 'gmail' AND is_archived = 0
                 AND is_from_me = 1 AND archive_batch IS NULL AND NOT {}",
                others_wait_clause("messages.context_id")
            );
            let conversations = conn
                .prepare(&format!(
                    "SELECT DISTINCT conversation_id FROM main.messages WHERE {alone}"
                ))?
                .query_map(params![connection_id], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            let mut filed = 0;
            for id in conversations {
                if identity::is_self_chat(conn, &id)? == Some(false) {
                    filed += conn
                        .prepare_cached(&format!(
                            "UPDATE main.messages SET is_archived = 1
                             WHERE conversation_id = ?2 AND {alone}"
                        ))?
                        .execute(params![connection_id, id])?;
                }
            }
            debug!(connection_id, filed, "archived the user's own messages");
            Ok(filed)
        })
    }

    /// Archive one message, without its context group. Returns whether it was
    /// in the inbox.
    pub fn mark_message_archived(&self, id: &str) -> Result<bool, DbError> {
        let updated = self.conn()?.execute(
            "UPDATE main.messages SET is_archived = 1, archive_batch = ?2
             WHERE id = ?1 AND is_archived = 0",
            params![id, new_batch_id()],
        )?;
        Ok(updated > 0)
    }

    /// Replace a message's metadata. Returns `false` when there is no such
    /// message, or it is deleted.
    pub fn update_message_metadata(
        &self,
        id: &str,
        metadata: &serde_json::Value,
    ) -> Result<bool, DbError> {
        debug!(message_id = %id, "updating message metadata");
        self.edit_message_metadata(id, |stored| *stored = metadata.clone())
    }

    /// Change a message's metadata from its current value (`Null` when it has
    /// none), without losing what another process writes at the same time.
    /// Returns `false` when there is no such message, or it is deleted: a
    /// late reaction or download must not add to a tombstone.
    pub fn edit_message_metadata(
        &self,
        id: &str,
        edit: impl FnOnce(&mut serde_json::Value),
    ) -> Result<bool, DbError> {
        super::super::in_immediate_tx(&*self.conn()?, |conn| {
            let stored: Option<Option<String>> = conn
                .query_row(
                    "SELECT metadata FROM main.messages WHERE id = ?1",
                    params![id],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(stored) = stored else {
                return Ok(false);
            };
            let mut metadata: serde_json::Value = stored
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            if is_deleted(&metadata) {
                return Ok(false);
            }
            edit(&mut metadata);
            conn.execute(
                "UPDATE main.messages SET metadata = ?2 WHERE id = ?1",
                params![id, metadata.to_string()],
            )?;
            Ok(true)
        })
    }

    /// Apply a reaction change to a stored message. Returns `false` when there
    /// is no such message.
    pub fn apply_reaction_change(
        &self,
        id: &str,
        change: &ReactionChange,
    ) -> Result<bool, DbError> {
        self.edit_message_metadata(id, |metadata| change.apply(metadata))
    }
}
