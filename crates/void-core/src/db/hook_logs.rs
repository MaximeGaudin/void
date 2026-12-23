//! Hook execution log persistence.

use std::collections::HashMap;

use rusqlite::params;

use super::row::{row_to_conversation, row_to_message, CONVERSATION_COLUMNS, MESSAGE_COLUMNS};
use super::Database;
use crate::error::DbError;
use crate::hooks::{Hook, HookExecResult, HookRunStart, RunStatus, Trigger, TriggerKind};

impl Database {
    /// Record a run that is over (or never started, when it was dropped).
    pub fn insert_hook_log(&self, log: &crate::hooks::HookLogInsert<'_>) -> Result<(), DbError> {
        let status = if log.success {
            RunStatus::Success
        } else {
            RunStatus::Failed
        };
        self.conn()?.execute(
            "INSERT INTO hook_logs (hook_name, trigger_type, started_at, duration_ms, success,
                 result, error, message_id, input_prompt, raw_output, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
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
                status.as_str(),
            ],
        )?;
        Ok(())
    }

    /// Record a run that starts now, by this process.
    pub fn start_hook_run(&self, run: &HookRunStart<'_>) -> Result<(), DbError> {
        self.conn()?.execute(
            "INSERT INTO hook_logs (run_id, hook_name, trigger_type, started_at, duration_ms,
                 success, message_id, input_prompt, status, pid)
             VALUES (?1, ?2, ?3, ?4, 0, 0, ?5, ?6, 'running', ?7)",
            params![
                run.run_id,
                run.hook_name,
                run.trigger_type,
                run.started_at,
                run.message_id,
                run.input_prompt,
                std::process::id(),
            ],
        )?;
        Ok(())
    }

    /// Record the end of a run: its result, or why its agent could not run.
    pub fn finish_hook_run(
        &self,
        run_id: &str,
        duration_ms: i64,
        result: &anyhow::Result<HookExecResult>,
    ) -> Result<(), DbError> {
        let crash = result.as_ref().err().map(|e| format!("crashed — {e}"));
        let exec = result.as_ref().ok();
        let status = exec.map_or(RunStatus::Failed, |r| r.status);
        self.conn()?.execute(
            "UPDATE hook_logs SET status = ?2, success = ?3, duration_ms = ?4, result = ?5,
                 error = ?6, raw_output = ?7, pid = NULL
             WHERE run_id = ?1",
            params![
                run_id,
                status.as_str(),
                (status == RunStatus::Success) as i32,
                duration_ms,
                exec.map(|r| r.result_summary.as_str()),
                exec.map_or(crash.as_deref(), |r| r.error.as_deref()),
                exec.map(|r| r.raw_output.as_str()),
            ],
        )?;
        Ok(())
    }

    /// Mark the runs a former process left in progress. Called by the sync
    /// daemon at start: it is the only one to run hooks, except `void hook
    /// test`, whose runs are left alone while `is_alive` knows their process.
    pub fn interrupt_stale_hook_runs(
        &self,
        is_alive: impl Fn(u32) -> bool,
    ) -> Result<usize, DbError> {
        let conn = self.conn()?;
        let running: Vec<(i64, String, Option<u32>)> = conn
            .prepare("SELECT id, trigger_type, pid FROM hook_logs WHERE status = 'running'")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?;
        let mut marked = 0;
        for (id, trigger, pid) in running {
            if trigger == TriggerKind::Test.as_str() && pid.is_some_and(&is_alive) {
                continue;
            }
            marked += conn.execute(
                "UPDATE hook_logs SET status = 'interrupted', pid = NULL,
                     error = 'void stopped before the end of this run'
                 WHERE id = ?1 AND status = 'running'",
                [id],
            )?;
        }
        Ok(marked)
    }

    /// Drop the prompt and the raw output of the runs started before
    /// `outputs_before`, and delete the runs and actions older than
    /// `runs_before` (epoch seconds). Runs in progress are kept.
    pub fn prune_hook_logs(&self, outputs_before: i64, runs_before: i64) -> Result<(), DbError> {
        super::in_immediate_tx(&*self.conn()?, |conn| {
            conn.execute(
                "DELETE FROM hook_logs WHERE started_at < ?1 AND status != 'running'",
                [runs_before],
            )?;
            conn.execute(
                "DELETE FROM hook_actions WHERE created_at < ?1",
                [runs_before],
            )?;
            conn.execute(
                "UPDATE hook_logs SET input_prompt = NULL, raw_output = NULL
                 WHERE started_at < ?1 AND status != 'running'
                   AND (input_prompt IS NOT NULL OR raw_output IS NOT NULL)",
                [outputs_before],
            )?;
            Ok(())
        })
    }

    /// Latest execution of each hook that has run at least once, `void hook
    /// test` left out (used by `void doctor`).
    pub fn hook_last_runs(&self) -> Result<Vec<crate::hooks::HookRunSummary>, DbError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT h.hook_name, h.started_at, h.status, c.runs
         FROM hook_logs h
         JOIN (SELECT hook_name, MAX(id) AS last_id, COUNT(*) AS runs
               FROM hook_logs WHERE trigger_type != 'test' GROUP BY hook_name) c
           ON h.id = c.last_id
         ORDER BY h.hook_name",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(crate::hooks::HookRunSummary {
                hook_name: row.get(0)?,
                last_started_at: row.get(1)?,
                last_status: RunStatus::parse(&row.get::<_, String>(2)?),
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
