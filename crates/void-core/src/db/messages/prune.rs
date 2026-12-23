use rusqlite::{params, Connection};
use serde_json::Value;

use crate::db::Database;
use crate::error::DbError;

const DELETE_BATCH: usize = 1000;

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
    /// Hook log rows (prompt and agent output) older than the cutoff.
    pub hook_logs_deleted: usize,
    /// Snoozes whose messages are all gone, or that resurfaced before the cutoff.
    pub snoozes_deleted: usize,
    /// `local_path` values from deleted message metadata. Caller removes the files.
    pub file_paths: Vec<String>,
}

fn local_paths_before(conn: &Connection, before_ts: i64) -> Result<Vec<String>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT metadata FROM messages
         WHERE timestamp < ?1 AND is_saved = 0 AND metadata LIKE '%local_path%'",
    )?;
    let rows = stmt.query_map(params![before_ts], |row| row.get::<_, String>(0))?;
    let mut paths = Vec::new();
    for row in rows {
        let Ok(value) = serde_json::from_str::<Value>(&row?) else {
            continue;
        };
        collect_local_paths(&value, &mut paths);
    }
    Ok(paths)
}

fn collect_local_paths(value: &Value, out: &mut Vec<String>) {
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
        Ok(())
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
            "INSERT OR IGNORE INTO temp.pruned_conversations (id)
         SELECT DISTINCT conversation_id FROM messages WHERE timestamp < ?1 AND is_saved = 0",
            params![before_ts],
        )?;

        let mut messages_deleted = 0usize;
        loop {
            let n = conn.execute(
                "DELETE FROM messages WHERE rowid IN (
                SELECT rowid FROM messages WHERE timestamp < ?1 AND is_saved = 0 LIMIT ?2
            )",
                params![before_ts, DELETE_BATCH as i64],
            )?;
            if n == 0 {
                break;
            }
            messages_deleted += n;
        }

        let conversations_deleted = conn.execute(CONVERSATION_DELETE_SQL, [])?;
        conn.execute_batch("DROP TABLE temp.pruned_conversations")?;

        // `hook_logs.started_at` is epoch seconds, like `before_ts`.
        let hook_logs_deleted = conn.execute(
            "DELETE FROM hook_logs WHERE started_at < ?1",
            params![before_ts],
        )?;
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
            hook_logs_deleted,
            snoozes_deleted,
            file_paths,
        })
    }
}
