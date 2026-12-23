//! Snoozed inbox items (`void snooze`).
//!
//! A snooze covers the same rows as `void archive`: a message and every sibling
//! sharing its `context_id`. Snoozing archives them; the sync daemon brings
//! them back (`is_archived = 0`) when `snoozed_until` passes, or earlier when
//! an unarchived message shows up in the group (a new reply, or the item moved
//! back to the inbox on the service itself).

use std::collections::HashMap;

use rusqlite::{params, Connection, OptionalExtension, Row};
use tracing::debug;

use super::Database;
use crate::error::DbError;
use crate::models::{Message, Snooze};

const SNOOZE_COLUMNS: &str = "group_key, message_id, conversation_id, connection_id, connector, context_id, snoozed_at, snoozed_until, resurfaced_at";

/// Rows of the snoozed group: the context group, or the message alone.
/// `?1` is the context id (may be NULL), `?2` the message id.
const GROUP_CLAUSE: &str = "((?1 IS NOT NULL AND context_id = ?1) OR (?1 IS NULL AND id = ?2))";

/// The message `id` left the context group `from` for `to`: a Slack message
/// leaves its one-hour group for a thread at the first reply. When the former
/// group is snoozed the message was hidden with it, and nothing would bring it
/// back: snooze its new group until the same time. The former snooze stays for
/// the messages it still covers, if one is not deleted. An active snooze of the new group is kept.
pub(super) fn follow_context(
    conn: &Connection,
    id: &str,
    from: Option<&str>,
    to: &str,
) -> Result<(), DbError> {
    let old_key = Snooze::group_key_for(id, from);
    let new_key = Snooze::group_key_for(id, Some(to));
    let snoozed: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM snoozes WHERE group_key = ?1 AND resurfaced_at IS NULL)",
        params![old_key],
        |row| row.get(0),
    )?;
    if !snoozed {
        return Ok(());
    }
    conn.execute(
        "DELETE FROM snoozes WHERE group_key = ?1 AND resurfaced_at IS NOT NULL",
        params![new_key],
    )?;
    conn.execute(
        &format!(
            "INSERT OR IGNORE INTO snoozes ({SNOOZE_COLUMNS})
             SELECT ?2, ?3, conversation_id, connection_id, connector, ?4,
                    snoozed_at, snoozed_until, NULL
             FROM snoozes WHERE group_key = ?1"
        ),
        params![old_key, new_key, id, to],
    )?;
    let left: Option<String> = conn
        .query_row(
            &format!(
                "SELECT id FROM messages WHERE context_id = ?1 AND {}
                 ORDER BY timestamp DESC, id DESC LIMIT 1",
                super::row::not_deleted("messages")
            ),
            params![from],
            |row| row.get(0),
        )
        .optional()?;
    match left {
        Some(other) => conn.execute(
            "UPDATE snoozes SET message_id = ?2 WHERE group_key = ?1 AND message_id = ?3",
            params![old_key, other, id],
        )?,
        None => conn.execute("DELETE FROM snoozes WHERE group_key = ?1", params![old_key])?,
    };
    Ok(())
}

/// Why a snooze ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeReason {
    /// `snoozed_until` passed.
    Due,
    /// A message of the group is back in the inbox before the wake-up time.
    Interrupted,
}

impl WakeReason {
    pub fn as_str(self) -> &'static str {
        match self {
            WakeReason::Due => "due",
            WakeReason::Interrupted => "new_activity",
        }
    }
}

fn row_to_snooze(row: &Row) -> rusqlite::Result<Snooze> {
    Ok(Snooze {
        group_key: row.get(0)?,
        message_id: row.get(1)?,
        conversation_id: row.get(2)?,
        connection_id: row.get(3)?,
        connector: row.get(4)?,
        context_id: row.get(5)?,
        snoozed_at: row.get(6)?,
        snoozed_until: row.get(7)?,
        resurfaced_at: row.get(8)?,
    })
}

/// Snoozes still waiting, soonest first.
fn list_active(conn: &Connection) -> Result<Vec<Snooze>, DbError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {SNOOZE_COLUMNS} FROM snoozes WHERE resurfaced_at IS NULL ORDER BY snoozed_until ASC, group_key ASC"
    ))?;
    let rows = stmt.query_map([], row_to_snooze)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

fn insert_snooze(
    conn: &Connection,
    msg: &Message,
    snoozed_at: i64,
    snoozed_until: i64,
) -> Result<Snooze, DbError> {
    let snooze = Snooze {
        group_key: Snooze::group_key_for(&msg.id, msg.context_id.as_deref()),
        message_id: msg.id.clone(),
        conversation_id: msg.conversation_id.clone(),
        connection_id: msg.connection_id.clone(),
        connector: msg.connector.clone(),
        context_id: msg.context_id.clone(),
        snoozed_at,
        snoozed_until,
        resurfaced_at: None,
    };
    conn.execute(
    &format!(
        "INSERT OR REPLACE INTO main.snoozes ({SNOOZE_COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL)"
    ),
    params![
        snooze.group_key,
        snooze.message_id,
        snooze.conversation_id,
        snooze.connection_id,
        snooze.connector,
        snooze.context_id,
        snooze.snoozed_at,
        snooze.snoozed_until,
    ],
)?;
    debug!(group_key = %snooze.group_key, snoozed_until, "snoozed");
    Ok(snooze)
}

impl Database {
    /// Insert or replace the snooze of `msg`'s group.
    pub fn snooze_message(
        &self,
        msg: &Message,
        snoozed_at: i64,
        snoozed_until: i64,
    ) -> Result<Snooze, DbError> {
        insert_snooze(&*self.conn()?, msg, snoozed_at, snoozed_until)
    }

    /// Archive `msg` with its context group and record its snooze, both or
    /// neither. Returns the newly archived messages, like
    /// [`Self::mark_message_archived_with_context`].
    pub fn archive_until(
        &self,
        msg: &Message,
        snoozed_at: i64,
        snoozed_until: i64,
    ) -> Result<(Vec<Message>, Snooze), DbError> {
        super::in_immediate_tx(&*self.conn()?, |conn| {
            let archived = super::messages::archive_with_context_in_tx(conn, &msg.id)?;
            let snooze = insert_snooze(conn, msg, snoozed_at, snoozed_until)?;
            Ok((archived, snooze))
        })
    }

    pub fn snooze_for_message(&self, msg: &Message) -> Result<Option<Snooze>, DbError> {
        let guard = self.conn()?;
        let conn: &Connection = &guard;
        let key = Snooze::group_key_for(&msg.id, msg.context_id.as_deref());
        conn.query_row(
            &format!("SELECT {SNOOZE_COLUMNS} FROM snoozes WHERE group_key = ?1"),
            params![key],
            row_to_snooze,
        )
        .optional()
        .map_err(Into::into)
    }

    /// Remove the snooze row of `msg`'s group, active or resurfaced.
    pub fn delete_snooze_for_message(&self, msg: &Message) -> Result<bool, DbError> {
        let guard = self.conn()?;
        let conn: &Connection = &guard;
        let key = Snooze::group_key_for(&msg.id, msg.context_id.as_deref());
        Ok(conn.execute(
            "DELETE FROM main.snoozes WHERE group_key = ?1",
            params![key],
        )? > 0)
    }

    pub fn list_active_snoozes(&self) -> Result<Vec<Snooze>, DbError> {
        list_active(&*self.conn()?)
    }

    /// Active snoozes that must end now, with the reason.
    pub fn snoozes_to_wake(&self, now: i64) -> Result<Vec<(Snooze, WakeReason)>, DbError> {
        let guard = self.conn()?;
        let conn: &Connection = &guard;
        let mut out = Vec::new();
        let mut has_unarchived = conn.prepare(&format!(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE {GROUP_CLAUSE} AND is_archived = 0 AND {})",
            super::row::not_deleted("messages")
        ))?;
        for snooze in list_active(conn)? {
            if snooze.snoozed_until <= now {
                out.push((snooze, WakeReason::Due));
                continue;
            }
            let back: bool = has_unarchived
                .query_row(params![snooze.context_id, snooze.message_id], |row| {
                    row.get(0)
                })?;
            if back {
                out.push((snooze, WakeReason::Interrupted));
            }
        }
        Ok(out)
    }

    /// Unarchive the group and mark the snooze as resurfaced at `now`.
    /// Returns the number of messages put back in the inbox.
    pub fn resurface_snooze(&self, snooze: &Snooze, now: i64) -> Result<usize, DbError> {
        let guard = self.conn()?;
        let conn: &Connection = &guard;
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
        let unarchived = tx.execute(
            &format!(
                "UPDATE main.messages SET is_archived = 0 WHERE id IN
                 (SELECT id FROM messages WHERE {GROUP_CLAUSE} AND is_archived = 1)"
            ),
            params![snooze.context_id, snooze.message_id],
        )?;
        tx.execute(
            "UPDATE main.snoozes SET resurfaced_at = ?2 WHERE group_key = ?1 AND resurfaced_at IS NULL",
            params![snooze.group_key, now],
        )?;
        tx.commit()?;
        debug!(group_key = %snooze.group_key, unarchived, "resurfaced snooze");
        Ok(unarchived)
    }

    /// Unarchive the group and drop its snooze row (`void unsnooze`).
    pub fn cancel_snooze(&self, snooze: &Snooze) -> Result<usize, DbError> {
        let guard = self.conn()?;
        let conn: &Connection = &guard;
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
        let unarchived = tx.execute(
            &format!(
                "UPDATE main.messages SET is_archived = 0 WHERE id IN
                 (SELECT id FROM messages WHERE {GROUP_CLAUSE} AND is_archived = 1)"
            ),
            params![snooze.context_id, snooze.message_id],
        )?;
        tx.execute(
            "DELETE FROM main.snoozes WHERE group_key = ?1",
            params![snooze.group_key],
        )?;
        tx.commit()?;
        Ok(unarchived)
    }

    /// Snooze rows (active or resurfaced) of the given messages' groups, keyed by group key.
    pub fn snoozes_for_messages(
        &self,
        messages: &[Message],
    ) -> Result<HashMap<String, Snooze>, DbError> {
        let guard = self.conn()?;
        let conn: &Connection = &guard;
        let mut out = HashMap::new();
        if messages.is_empty() {
            return Ok(out);
        }
        let mut stmt = conn.prepare(&format!(
            "SELECT {SNOOZE_COLUMNS} FROM snoozes WHERE group_key = ?1"
        ))?;
        for msg in messages {
            let key = Snooze::group_key_for(&msg.id, msg.context_id.as_deref());
            if out.contains_key(&key) {
                continue;
            }
            if let Some(s) = stmt.query_row(params![key], row_to_snooze).optional()? {
                out.insert(key, s);
            }
        }
        Ok(out)
    }
}
