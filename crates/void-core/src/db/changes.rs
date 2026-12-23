//! The log of what changed in the store, read by `void watch`.
//!
//! Triggers fill the `changes` table, so a change is recorded in the
//! transaction that makes it, whatever code or process writes, and never
//! without it. A row says *what* changed, not how: the client reads the
//! message again. Only what a client can see counts: an upsert that stores the
//! same message again adds nothing.
//!
//! **`seq`** is the time of the change in microseconds, or the last one plus
//! one when that is higher. It therefore only grows, SQLite's
//! `AUTOINCREMENT` remembers it when the table is emptied, and it is not the
//! `seq` of another change in a database that was restored or created again. A
//! reader's position is good when a change with exactly that `seq` is in the
//! log ([`Database::changes_since`]); otherwise what followed it is unknown,
//! and the reader has to start again.
//!
//! What the triggers cannot tell apart is written by hand with [`log_reset`]:
//! deleting old messages (retention) is no news for a client, dropping a
//! connection is.

use rusqlite::{params, Connection, OptionalExtension};

use super::Database;
use crate::error::DbError;

/// Every type a change can have, but `reset`.
pub const CHANGE_TYPES: &[&str] = &[
    "message.new",
    "message.edited",
    "message.deleted",
    "message.reactions",
    "message.archived",
    "message.unarchived",
    "message.snoozed",
    "message.resurfaced",
    "message.updated",
    "conversation.updated",
    "sync.status",
];

/// Type of the change after which everything has to be loaded again.
pub const RESET: &str = "reset";

/// How long changes are kept.
const KEPT_MICROS: i64 = 7 * 86_400 * 1_000_000;
/// Most changes kept: a first sync can store a million messages.
const MAX_KEPT: i64 = 200_000;

/// SQL: the `seq` of the next change. Only functions every SQLite has, since
/// any program that writes to the store runs the triggers.
const NEXT_SEQ: &str = "MAX(
    COALESCE((SELECT MAX(seq) FROM changes), 0) + 1,
    COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'changes'), 0) + 1,
    CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER) * 1000)";

/// One row of the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub seq: i64,
    /// One of [`CHANGE_TYPES`], or [`RESET`].
    pub kind: String,
    /// `None` when unknown: a connection without any conversation.
    pub connector: Option<String>,
    /// `None` for a reset of everything.
    pub connection_id: Option<String>,
    pub conversation_id: Option<String>,
    pub message_id: Option<String>,
}

/// Answer of [`Database::changes_since`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Changes {
    /// The changes, oldest first, and the position after them.
    Next { changes: Vec<Change>, position: i64 },
    /// The position is not in the log any more: start again from this one.
    Lost { position: i64 },
}

/// SQL: `<row>.metadata`, NULL when it is not JSON (reading it would make the
/// write fail).
fn metadata(row: &str) -> String {
    format!("CASE WHEN json_valid({row}.metadata) THEN {row}.metadata END")
}

/// SQL: whether the message `row` is a tombstone.
fn deleted(row: &str) -> String {
    format!(
        "COALESCE(json_type({}, '$.deleted_at') = 'integer', 0)",
        metadata(row)
    )
}

/// SQL condition: `expression` differs between the old and the new row.
fn differs(expression: impl Fn(&str) -> String) -> String {
    format!("{} IS NOT {}", expression("new"), expression("old"))
}

/// SQL: the part of the metadata that `message.updated` and
/// `conversation.updated` are about, as text to compare. Without what has a
/// type of its own, void's own notes, and the query of web addresses: services
/// sign those for some hours, so each sync brings the same file under another
/// one.
fn compared_metadata(row: &str) -> String {
    format!(
        "(SELECT group_concat(fullkey || '=' || CASE
                     WHEN type = 'text' AND atom LIKE 'http%' AND instr(atom, '?') > 0
                         THEN substr(atom, 1, instr(atom, '?'))
                     ELSE type || atom
                 END, char(10))
            FROM json_tree(json_remove({}, '$.reactions', '$.reactions_updated_at', '$.edited_at'))
           WHERE atom IS NOT NULL AND key IS NOT 'download_skipped')",
        metadata(row)
    )
}

/// SQL statement for a trigger: log `kind` (an SQL expression) for a message
/// or conversation row, when `condition` holds.
fn log(kind: &str, conversation: &str, message: &str, condition: &str) -> String {
    format!(
        "INSERT INTO changes (seq, type, connector, connection_id, conversation_id, message_id)
         SELECT {NEXT_SEQ}, {kind}, new.connector, new.connection_id, {conversation}, {message}
          WHERE {condition};"
    )
}

/// SQL statements for a trigger: a row changed its id or connection. Whole connections do
/// it at once: only the last of a run of resets is kept.
fn log_new_identity() -> String {
    format!(
        "DELETE FROM changes
          WHERE seq = (SELECT MAX(seq) FROM changes)
            AND type = '{RESET}' AND connection_id IS new.connection_id;
         {}",
        log(&format!("'{RESET}'"), "NULL", "NULL", "1")
    )
}

/// SQL: the trigger for the changes of a message. `also`: more SQL for what
/// makes a `message.updated`.
fn message_update_trigger(also: &str) -> String {
    let on_message = |kind: &str, condition: &str| {
        log(
            &format!("'{kind}'"),
            "new.conversation_id",
            "new.id",
            condition,
        )
    };
    let alive = format!("NOT {}", deleted("new"));
    let edited_at = |row: &str| format!("json_extract({}, '$.edited_at')", metadata(row));
    let reactions = |row: &str| {
        format!(
            "COALESCE(NULLIF(json_extract({}, '$.reactions'), '[]'), '')",
            metadata(row)
        )
    };
    let edited = format!(
        "(new.body IS NOT old.body OR {metadata} AND {edited_at})",
        metadata = "new.metadata IS NOT old.metadata",
        edited_at = differs(edited_at),
    );
    let message_details = format!(
        "new.conversation_id IS NOT old.conversation_id
        OR new.is_saved IS NOT old.is_saved
        OR new.media_type IS NOT old.media_type
        OR new.reply_to_id IS NOT old.reply_to_id
        OR new.context_id IS NOT old.context_id
        OR old.is_from_me IS NOT NULL AND new.is_from_me IS NOT old.is_from_me
        {also}"
    );
    let new_details = format!(
        "new.metadata IS NOT old.metadata AND {}",
        differs(compared_metadata)
    );
    format!(
        "CREATE TRIGGER changes_message_update AFTER UPDATE ON messages
        WHEN new.id IS old.id AND new.connection_id IS old.connection_id AND NOT {was_deleted}
            AND (new.body IS NOT old.body
                 OR new.metadata IS NOT old.metadata
                 OR new.is_archived IS NOT old.is_archived
                 OR {message_details})
        BEGIN
            {deleted}
            {edited_row}
            {reactions}
            {archived}
            {unarchived}
            {updated}
        END;",
        was_deleted = deleted("old"),
        deleted = on_message("message.deleted", &deleted("new")),
        edited_row = on_message("message.edited", &format!("{alive} AND {edited}")),
        reactions = on_message(
            "message.reactions",
            &format!(
                "{alive} AND new.metadata IS NOT old.metadata AND {}",
                differs(reactions)
            )
        ),
        archived = on_message(
            "message.archived",
            &format!("{alive} AND new.is_archived != 0 AND old.is_archived = 0")
        ),
        unarchived = on_message(
            "message.unarchived",
            &format!("{alive} AND new.is_archived = 0 AND old.is_archived != 0")
        ),
        // A client reads the whole message again after an edit.
        updated = on_message(
            "message.updated",
            &format!("{alive} AND NOT {edited} AND ({message_details} OR {new_details})")
        ),
    )
}

/// SQL: the trigger for the changes of a conversation.
fn conversation_update_trigger() -> String {
    let new_details = format!(
        "new.metadata IS NOT old.metadata AND {}",
        differs(compared_metadata)
    );
    format!(
        "CREATE TRIGGER changes_conversation_update AFTER UPDATE ON conversations
        WHEN new.id IS old.id AND new.connection_id IS old.connection_id
            AND (new.name IS NOT old.name
                 OR new.is_muted IS NOT old.is_muted
                 OR new.unread_count IS NOT old.unread_count
                 OR new.kind IS NOT old.kind
                 OR {new_details})
        BEGIN
            {conversation_updated}
        END;",
        conversation_updated = log("'conversation.updated'", "new.id", "NULL", "1"),
    )
}

/// Schema v24: `alter` adds the read state of messages and changes
/// `conversations.unread_count`, which the triggers name.
///
/// As for `is_from_me`, learning what was not known is no news: the first
/// look at a conversation does it for its whole history.
pub(super) fn with_read_state(
    conn: &Connection,
    alter: impl FnOnce() -> Result<(), DbError>,
) -> Result<(), DbError> {
    conn.execute_batch(
        "DROP TRIGGER changes_message_update; DROP TRIGGER changes_conversation_update;",
    )?;
    alter()?;
    conn.execute_batch(&message_update_trigger(
        "OR old.is_read IS NOT NULL AND new.is_read IS NOT old.is_read",
    ))?;
    conn.execute_batch(&conversation_update_trigger())?;
    Ok(())
}

/// The table, its first row and its triggers (a migration). Nothing is logged
/// for what the store already holds.
///
/// It is schema v23: once released, change it with a new migration that drops
/// and creates the triggers again.
pub(super) fn create(conn: &Connection) -> Result<(), DbError> {
    let status_key = crate::sync::SUPERVISOR_STATUS_KEY;
    conn.execute_batch(&format!(
        "
        CREATE TABLE changes (
            seq             INTEGER PRIMARY KEY AUTOINCREMENT,
            type            TEXT NOT NULL,
            connector       TEXT,
            connection_id   TEXT,
            conversation_id TEXT,
            message_id      TEXT
        );

        CREATE TRIGGER changes_message_insert AFTER INSERT ON messages BEGIN
            {inserted}
        END;

        {message_update}

        CREATE TRIGGER changes_message_identity AFTER UPDATE OF id, connection_id ON messages
        WHEN new.id IS NOT old.id OR new.connection_id IS NOT old.connection_id
        BEGIN
            {new_identity}
        END;

        CREATE TRIGGER changes_conversation_insert AFTER INSERT ON conversations BEGIN
            {conversation_inserted}
        END;

        {conversation_update}

        CREATE TRIGGER changes_conversation_identity AFTER UPDATE OF id, connection_id ON conversations
        WHEN new.id IS NOT old.id OR new.connection_id IS NOT old.connection_id
        BEGIN
            {new_identity}
        END;

        CREATE TRIGGER changes_snooze_insert AFTER INSERT ON snoozes
        WHEN new.resurfaced_at IS NULL
        BEGIN
            {snoozed}
        END;

        CREATE TRIGGER changes_snooze_update AFTER UPDATE OF resurfaced_at ON snoozes
        WHEN old.resurfaced_at IS NULL AND new.resurfaced_at IS NOT NULL
        BEGIN
            {resurfaced}
        END;

        CREATE TRIGGER changes_status_insert AFTER INSERT ON sync_state
        WHEN new.key = '{status_key}'
        BEGIN
            {status}
        END;

        CREATE TRIGGER changes_status_update AFTER UPDATE OF value ON sync_state
        WHEN new.key = '{status_key}' AND new.value IS NOT old.value
        BEGIN
            {status}
        END;
        ",
        inserted = log(
            &format!(
                "CASE WHEN {} THEN 'message.deleted' ELSE 'message.new' END",
                deleted("new")
            ),
            "new.conversation_id",
            "new.id",
            "1"
        ),
        message_update = message_update_trigger(""),
        conversation_update = conversation_update_trigger(),
        new_identity = log_new_identity(),
        conversation_inserted = log("'conversation.updated'", "new.id", "NULL", "1"),
        snoozed = log(
            "'message.snoozed'",
            "new.conversation_id",
            "new.message_id",
            "1"
        ),
        resurfaced = log(
            "'message.resurfaced'",
            "new.conversation_id",
            "new.message_id",
            "1"
        ),
        status = format_args!(
            "INSERT INTO changes (seq, type, connector, connection_id)
             SELECT {NEXT_SEQ}, 'sync.status',
                    (SELECT connector FROM conversations
                      WHERE connection_id = new.connection_id LIMIT 1),
                    new.connection_id;"
        ),
    ))?;
    // The log is never empty: every position is the `seq` of a row.
    log_reset(conn, None)
}

/// Log that what clients know of `connection_id` (of everything, `None`) has
/// to be loaded again.
pub(super) fn log_reset(conn: &Connection, connection_id: Option<&str>) -> Result<(), DbError> {
    conn.execute(
        &format!(
            "INSERT INTO main.changes (seq, type, connection_id)
             SELECT {}, '{RESET}', ?1",
            NEXT_SEQ.replace("FROM ", "FROM main.")
        ),
        params![connection_id],
    )?;
    Ok(())
}

/// `seq` of the last change ever logged.
fn last_seq(conn: &Connection) -> Result<i64, DbError> {
    Ok(conn
        .query_row(
            "SELECT seq FROM main.sqlite_sequence WHERE name = 'changes'",
            [],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(0))
}

impl Database {
    /// The position after every change made so far.
    pub fn last_change(&self) -> Result<i64, DbError> {
        last_seq(&*self.conn()?)
    }

    /// At most `limit` changes after `position`. One short read transaction:
    /// it holds no lock and keeps no snapshot once it returns.
    ///
    /// On a restricted handle the changes of other connections are skipped,
    /// but the position moves past them.
    pub fn changes_since(&self, position: i64, limit: usize) -> Result<Changes, DbError> {
        let conn = self.conn()?;
        let tx = conn.unchecked_transaction()?;
        let last = last_seq(&tx)?;
        let known = position == last
            || tx
                .query_row(
                    "SELECT 1 FROM main.changes WHERE seq = ?1",
                    params![position],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
        if !known {
            return Ok(Changes::Lost { position: last });
        }
        let changes = tx
            .prepare_cached(
                "SELECT seq, type, connector, connection_id, conversation_id, message_id
                   FROM changes WHERE seq > ?1 ORDER BY seq LIMIT ?2",
            )?
            .query_map(params![position, limit as i64], |r| {
                Ok(Change {
                    seq: r.get(0)?,
                    kind: r.get(1)?,
                    connector: r.get(2)?,
                    connection_id: r.get(3)?,
                    conversation_id: r.get(4)?,
                    message_id: r.get(5)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let position = match changes.last() {
            Some(change) if changes.len() == limit => change.seq,
            _ => last,
        };
        Ok(Changes::Next { changes, position })
    }

    /// A number that changes when another connection commits. Costs a look at
    /// shared memory, no read of the database.
    pub fn data_version(&self) -> Result<i64, DbError> {
        Ok(self
            .conn()?
            .query_row("PRAGMA data_version", [], |r| r.get(0))?)
    }

    /// Delete the changes older than a week, and the oldest ones above
    /// 200,000. The last one stays, for the clients that are up to date.
    /// Returns the number deleted.
    pub fn prune_changes(&self, now: i64) -> Result<usize, DbError> {
        self.prune_changes_to(now, MAX_KEPT)
    }

    fn prune_changes_to(&self, now: i64, max: i64) -> Result<usize, DbError> {
        Ok(self.conn()?.execute(
            "DELETE FROM changes
              WHERE seq < (SELECT MAX(seq) FROM changes)
                AND seq < MAX(?1, COALESCE(
                    (SELECT seq FROM changes ORDER BY seq DESC LIMIT 1 OFFSET ?2), 0))",
            params![now.saturating_mul(1_000_000) - KEPT_MICROS, max - 1],
        )?)
    }
}

#[cfg(test)]
#[path = "tests/changes.rs"]
mod tests;
