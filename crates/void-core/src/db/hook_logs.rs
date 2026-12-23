//! Hook execution log persistence.

use std::collections::HashMap;

use rusqlite::params;

use super::row::{row_to_conversation, row_to_message, CONVERSATION_COLUMNS, MESSAGE_COLUMNS};
use super::Database;
use crate::error::DbError;
use crate::hooks::{Hook, Trigger};

impl Database {
    pub fn insert_hook_log(&self, log: &crate::hooks::HookLogInsert<'_>) -> Result<(), DbError> {
        self.conn()?.execute(
        "INSERT INTO hook_logs (hook_name, trigger_type, started_at, duration_ms, success, result, error, message_id, input_prompt, raw_output)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            log.hook_name,
            log.trigger_type,
            log.started_at,
            log.duration_ms,
            log.success as i32,
            log.result,
            log.error,
            log.message_id,
            log.input_prompt,
            log.raw_output,
        ],
    )?;
        Ok(())
    }

    pub fn list_hook_logs(&self, limit: usize) -> Result<Vec<crate::hooks::HookLog>, DbError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
        "SELECT id, hook_name, trigger_type, started_at, duration_ms, success, result, error, message_id, input_prompt, raw_output
         FROM (SELECT * FROM hook_logs ORDER BY started_at DESC LIMIT ?1) ORDER BY started_at ASC",
    )?;
        let rows = stmt.query_map(params![limit as i64], |row| {
            Ok(crate::hooks::HookLog {
                id: row.get(0)?,
                hook_name: row.get(1)?,
                trigger_type: row.get(2)?,
                started_at: row.get(3)?,
                duration_ms: row.get(4)?,
                success: row.get::<_, i32>(5)? != 0,
                result: row.get(6)?,
                error: row.get(7)?,
                message_id: row.get(8)?,
                input_prompt: row.get(9)?,
                raw_output: row.get(10)?,
            })
        })?;
        let mut logs = Vec::new();
        for row in rows {
            logs.push(row?);
        }
        Ok(logs)
    }

    /// Latest execution of each hook that has run at least once (used by `void doctor`).
    pub fn hook_last_runs(&self) -> Result<Vec<crate::hooks::HookRunSummary>, DbError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT h.hook_name, h.started_at, h.success, c.runs
         FROM hook_logs h
         JOIN (SELECT hook_name, MAX(id) AS last_id, COUNT(*) AS runs
               FROM hook_logs GROUP BY hook_name) c
           ON h.id = c.last_id
         ORDER BY h.hook_name",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(crate::hooks::HookRunSummary {
                hook_name: row.get(0)?,
                last_started_at: row.get(1)?,
                last_success: row.get::<_, i32>(2)? != 0,
                runs: row.get(3)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Count the messages ingested (by `synced_at`) after `since` (unix
    /// seconds) that `hook` should have run for: accepted by its trigger and
    /// filters, recent enough when stored, not sent by the account, not in a
    /// muted conversation. `0` for a schedule hook or an invalid filter.
    pub fn count_messages_for_hook(&self, hook: &Hook, since: i64) -> Result<i64, DbError> {
        let Trigger::NewMessage { connector, .. } = &hook.trigger else {
            return Ok(0);
        };
        let conn = self.conn()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {CONVERSATION_COLUMNS} FROM conversations
             WHERE ?1 IS NULL OR connector = ?1"
        ))?;
        let conversations = stmt
            .query_map(params![connector], row_to_conversation)?
            .map(|c| c.map(|c| (c.id.clone(), c)))
            .collect::<Result<HashMap<_, _>, _>>()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {MESSAGE_COLUMNS} FROM messages
             WHERE synced_at > ?1 AND (?2 IS NULL OR connector = ?2)"
        ))?;
        let mut count = 0;
        for msg in stmt.query_map(params![since, connector], row_to_message)? {
            let msg = msg?;
            if hook.accepts_stored(&msg, conversations.get(&msg.conversation_id)) {
                count += 1;
            }
        }
        Ok(count)
    }
}
