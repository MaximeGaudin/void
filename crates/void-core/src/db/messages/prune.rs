use rusqlite::{params, Connection};
use serde_json::Value;

use crate::db::Database;
use crate::error::DbError;

const DELETE_BATCH: usize = 1000;

/// Messages past retention (`?1`). Mail still in the Gmail inbox is kept: the
/// hourly inbox refresh would download it again, every day. So are the
/// conversations a connector marks `pending`: they wait for an answer. And so
/// are the snoozed groups, until they are back and for a retention period more:
/// deleting them would lose what the user asked to see again. And the message a
/// scheduled reply answers: a service may want it quoted. And the replies that
/// a message with `--unless-reply` waits for: without them it would leave.
const EXPIRED: &str =
    "timestamp < ?1 AND is_saved = 0 AND NOT (connector = 'gmail' AND is_archived = 0)
     AND conversation_id NOT IN (
         SELECT id FROM conversations WHERE json_extract(metadata, '$.pending') = 1)
     AND id NOT IN (
         SELECT message_id FROM snoozes WHERE COALESCE(resurfaced_at, ?1) >= ?1)
     AND (context_id IS NULL OR context_id NOT IN (
         SELECT context_id FROM snoozes
         WHERE context_id IS NOT NULL AND COALESCE(resurfaced_at, ?1) >= ?1))
     AND id NOT IN (
         SELECT reply_to FROM scheduled_messages
         WHERE reply_to IS NOT NULL AND status NOT IN ('sent', 'cancelled'))
     AND NOT (is_from_me IS 0 AND EXISTS (
         SELECT 1 FROM scheduled_messages s
         WHERE s.unless_reply = 1 AND s.status NOT IN ('sent', 'cancelled')
           AND s.conversation_id = messages.conversation_id
           AND messages.timestamp >= s.created_at))";

/// Delete the conversations emptied by this prune. Uses
/// `idx_messages_conv_ts` for the `NOT EXISTS` probe.
pub(crate) const CONVERSATION_DELETE_SQL: &str = "DELETE FROM conversations
     WHERE id IN (SELECT id FROM temp.pruned_conversations)
       AND NOT EXISTS (SELECT 1 FROM messages WHERE messages.conversation_id = conversations.id)";

/// Rows removed by [`prune_before`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PruneResult {
    pub messages_deleted: usize,
    pub conversations_deleted: usize,
    /// Snoozes whose messages are all gone, or that resurfaced before the cutoff.
    pub snoozes_deleted: usize,
    /// `local_path` values from deleted message metadata. Caller removes the files.
    pub file_paths: Vec<String>,
}

fn local_paths_before(conn: &Connection, before_ts: i64) -> Result<Vec<String>, DbError> {
    local_paths(conn, EXPIRED, params![before_ts])
}

/// `local_path` values in the metadata of the messages matching `filter`.
fn local_paths(
    conn: &Connection,
    filter: &str,
    params: &[&dyn rusqlite::ToSql],
) -> Result<Vec<String>, DbError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT metadata FROM messages WHERE {filter} AND metadata LIKE '%local_path%'"
    ))?;
    let rows = stmt.query_map(params, |row| row.get::<_, String>(0))?;
    let mut paths = Vec::new();
    for row in rows {
        let Ok(value) = serde_json::from_str::<Value>(&row?) else {
            continue;
        };
        collect_local_paths(&value, &mut paths);
    }
    Ok(paths)
}

pub(in crate::db) fn collect_local_paths(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            if let Some(path) = map.get("local_path").and_then(|v| v.as_str()) {
                if !path.is_empty() {
                    out.push(path.to_string());
                }
            }
            for child in map.values() {
                collect_local_paths(child, out);
            }
        }
        Value::Array(items) => {
            for child in items {
                collect_local_paths(child, out);
            }
        }
        _ => {}
    }
}

impl Database {
    /// Rewrite the database file so deleted pages are returned to the OS.
    pub fn vacuum(&self) -> Result<(), DbError> {
        self.conn()?.execute_batch("VACUUM")?;
        self.checkpoint()
    }

    /// Move the WAL's content into the database and empty the WAL file. Does
    /// nothing while another process is reading: the next call will.
    pub fn checkpoint(&self) -> Result<(), DbError> {
        self.conn()?
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        Ok(())
    }

    /// Paths of the downloaded files the stored messages refer to.
    pub fn referenced_files(&self) -> Result<Vec<String>, DbError> {
        local_paths(&*self.conn()?, "1 = 1", &[])
    }

    /// Delete the calendar events that ended before `before_ts`.
    pub fn prune_events_before(&self, before_ts: i64) -> Result<usize, DbError> {
        Ok(self
            .conn()?
            .execute("DELETE FROM events WHERE end_at < ?1", params![before_ts])?)
    }

    /// Delete messages with `timestamp < before_ts`. Saved messages stay.
    ///
    /// A conversation that lost messages in this prune and has none left is deleted
    /// too. Conversations that never had a message (Slack stores every channel
    /// before its history) are kept. Full-text rows follow the delete triggers.
    ///
    /// Hook logs started before the cutoff are deleted too: they hold the triggering
    /// message in `input_prompt` and the agent transcript in `raw_output`, so they
    /// must not outlive the retention period. Snoozes left without any message, or
    /// resurfaced before the cutoff, are dropped.
    pub fn prune_messages_before(&self, before_ts: i64) -> Result<PruneResult, DbError> {
        let guard = self.conn()?;
        let conn: &Connection = &guard;
        let file_paths = local_paths_before(conn, before_ts)?;

        conn.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS pruned_conversations (id TEXT PRIMARY KEY);
         DELETE FROM temp.pruned_conversations;",
        )?;
        conn.execute(
            &format!(
                "INSERT OR IGNORE INTO temp.pruned_conversations (id)
         SELECT DISTINCT conversation_id FROM messages WHERE {EXPIRED}"
            ),
            params![before_ts],
        )?;

        let mut messages_deleted = 0usize;
        loop {
            let n = conn.execute(
                &format!(
                    "DELETE FROM messages WHERE rowid IN (
                SELECT rowid FROM messages WHERE {EXPIRED} LIMIT ?2
            )"
                ),
                params![before_ts, DELETE_BATCH as i64],
            )?;
            if n == 0 {
                break;
            }
            messages_deleted += n;
        }

        // A file shared twice in Slack has one copy: keep it while a newer
        // message uses it.
        let still_used: std::collections::HashSet<String> =
            local_paths(conn, "1 = 1", &[])?.into_iter().collect();
        let file_paths = file_paths
            .into_iter()
            .filter(|p| !still_used.contains(p))
            .collect();

        let conversations_deleted = conn.execute(CONVERSATION_DELETE_SQL, [])?;
        conn.execute_batch("DROP TABLE temp.pruned_conversations")?;

        let snoozes_deleted = conn.execute(
            "DELETE FROM snoozes
         WHERE (resurfaced_at IS NOT NULL AND resurfaced_at < ?1)
            OR (context_id IS NULL
                AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.id = snoozes.message_id))
            OR (context_id IS NOT NULL
                AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.context_id = snoozes.context_id))",
            params![before_ts],
        )?;

        Ok(PruneResult {
            messages_deleted,
            conversations_deleted,
            snoozes_deleted,
            file_paths,
        })
    }
}
