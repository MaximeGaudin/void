//! Journal of what a hook run changed (`hook_actions`), one row per message,
//! draft, event… concerned.
//!
//! A command writes its rows before it acts ([`Database::begin_hook_actions`])
//! and completes them afterwards, so an action whose process was killed
//! half-way still shows, as `pending`. No message text is ever stored.

use std::collections::{BTreeMap, HashMap};

use rusqlite::{params, params_from_iter, OptionalExtension};
use serde::Serialize;

use crate::db::Database;
use crate::error::DbError;

/// How an action ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionOutcome {
    /// Started; void did not record how it ended.
    #[default]
    Pending,
    /// Done. With an `error`, only in void: the remote service refused it.
    Done,
    /// Nothing to do (the message was already archived).
    Unchanged,
    Failed,
    /// Refused by a void guardrail before anything happened.
    Refused,
}

impl ActionOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Done => "done",
            Self::Unchanged => "unchanged",
            Self::Failed => "failed",
            Self::Refused => "refused",
        }
    }

    fn parse(s: &str) -> Self {
        [Self::Done, Self::Unchanged, Self::Failed, Self::Refused]
            .into_iter()
            .find(|o| o.as_str() == s)
            .unwrap_or_default()
    }
}

/// One journal row.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct HookAction {
    pub id: i64,
    /// The action this one comes with: archiving a message also archives the
    /// others of its thread.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<i64>,
    pub created_at: i64,
    /// `archive`, `send`, `draft_create`…
    pub action: String,
    pub outcome: ActionOutcome,
    pub connection_id: Option<String>,
    pub conversation_id: Option<String>,
    pub message_id: Option<String>,
    pub recipient: Option<String>,
    /// Subject of the message or title of the event.
    pub subject: Option<String>,
    /// What was created or changed besides messages: ID of the draft, the
    /// event or the message sent.
    pub object_id: Option<String>,
    /// Labels, emoji, snooze date, setting name…
    pub detail: Option<String>,
    pub error: Option<String>,
}

/// What started a run, as the void that runs the hook recorded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunTrigger {
    /// See [`super::TriggerKind`].
    pub trigger_type: String,
    pub message_id: Option<String>,
}

/// Number of actions of one run, those that come with another left out.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct ActionCounts {
    /// Done, by action.
    pub action_counts: BTreeMap<String, i64>,
    pub actions_refused: i64,
    pub actions_failed: i64,
}

const COLUMNS: &str = "id, parent_id, created_at, action, outcome, connection_id, \
                       conversation_id, message_id, recipient, subject, object_id, detail, error";

fn insert(
    conn: &rusqlite::Connection,
    run_id: &str,
    parent_id: Option<i64>,
    a: &HookAction,
) -> Result<i64, DbError> {
    conn.prepare_cached(
        "INSERT INTO hook_actions (run_id, parent_id, created_at, action, outcome, connection_id,
             conversation_id, message_id, recipient, subject, object_id, detail, error)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
    )?
    .execute(params![
        run_id,
        parent_id,
        a.created_at,
        a.action,
        a.outcome.as_str(),
        a.connection_id,
        a.conversation_id,
        a.message_id,
        a.recipient,
        a.subject,
        a.object_id,
        a.detail,
        a.error,
    ])?;
    Ok(conn.last_insert_rowid())
}

impl Database {
    /// Add `actions` to the journal of a run and return their ids.
    pub fn begin_hook_actions(
        &self,
        run_id: &str,
        actions: &[HookAction],
    ) -> Result<Vec<i64>, DbError> {
        crate::db::in_immediate_tx(&*self.conn()?, |conn| {
            actions
                .iter()
                .map(|a| insert(conn, run_id, a.parent_id, a))
                .collect()
        })
    }

    /// [`Self::begin_hook_actions`] for a hook limited to `max` actions per
    /// run: `None`, adding nothing, when these would exceed it. Refused
    /// actions do not count. Counting and adding are one transaction, so
    /// commands running at the same time cannot share the last action.
    ///
    /// `run_id` must be a run of `hook` in progress: without it there is
    /// nothing to count from.
    pub fn begin_limited_hook_actions(
        &self,
        run_id: &str,
        hook: &str,
        max: u32,
        actions: &[HookAction],
    ) -> Result<Option<Vec<i64>>, DbError> {
        crate::db::in_immediate_tx(&*self.conn()?, |conn| {
            let in_progress: bool = conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM hook_logs
                 WHERE run_id = ?1 AND hook_name = ?2 AND status = 'running')",
                [run_id, hook],
                |r| r.get(0),
            )?;
            if !in_progress {
                return Err(DbError::Other(format!(
                    "no run of the hook '{hook}' with this ID is in progress"
                )));
            }
            let taken: i64 = conn.query_row(
                "SELECT COUNT(*) FROM hook_actions
                 WHERE run_id = ?1 AND parent_id IS NULL AND outcome != 'refused'",
                [run_id],
                |r| r.get(0),
            )?;
            if taken + actions.len() as i64 > i64::from(max) {
                return Ok(None);
            }
            actions
                .iter()
                .map(|a| insert(conn, run_id, a.parent_id, a))
                .collect::<Result<_, _>>()
                .map(Some)
        })
    }

    /// What started the run `run_id` of `hook`; `None` unless it is in
    /// progress.
    pub fn hook_run_trigger(
        &self,
        run_id: &str,
        hook: &str,
    ) -> Result<Option<RunTrigger>, DbError> {
        let trigger = self.conn()?.query_row(
            "SELECT trigger_type, message_id FROM hook_logs
             WHERE run_id = ?1 AND hook_name = ?2 AND status = 'running'",
            [run_id, hook],
            |r| {
                Ok(RunTrigger {
                    trigger_type: r.get(0)?,
                    message_id: r.get(1)?,
                })
            },
        );
        Ok(trigger.optional()?)
    }

    /// Complete the rows `ids` with `actions` (same order), and add `more`:
    /// each with the index of the action it comes with, if any.
    pub fn finish_hook_actions(
        &self,
        run_id: &str,
        ids: &[i64],
        actions: &[HookAction],
        more: &[(Option<usize>, HookAction)],
    ) -> Result<(), DbError> {
        crate::db::in_immediate_tx(&*self.conn()?, |conn| {
            for (id, a) in ids.iter().zip(actions) {
                conn.prepare_cached(
                    "UPDATE hook_actions SET outcome = ?2, connection_id = ?3,
                         conversation_id = ?4, message_id = ?5, recipient = ?6, subject = ?7,
                         object_id = ?8, detail = ?9, error = ?10
                     WHERE id = ?1",
                )?
                .execute(params![
                    id,
                    a.outcome.as_str(),
                    a.connection_id,
                    a.conversation_id,
                    a.message_id,
                    a.recipient,
                    a.subject,
                    a.object_id,
                    a.detail,
                    a.error,
                ])?;
            }
            for (index, a) in more {
                let parent_id = index.and_then(|i| ids.get(i).copied());
                insert(conn, run_id, parent_id, a)?;
            }
            Ok(())
        })
    }

    /// The journal of a run, oldest first.
    pub fn hook_actions(&self, run_id: &str) -> Result<Vec<HookAction>, DbError> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM hook_actions WHERE run_id = ?1 ORDER BY id"
        ))?;
        let rows = stmt.query_map([run_id], |r| {
            Ok(HookAction {
                id: r.get(0)?,
                parent_id: r.get(1)?,
                created_at: r.get(2)?,
                action: r.get(3)?,
                outcome: ActionOutcome::parse(&r.get::<_, String>(4)?),
                connection_id: r.get(5)?,
                conversation_id: r.get(6)?,
                message_id: r.get(7)?,
                recipient: r.get(8)?,
                subject: r.get(9)?,
                object_id: r.get(10)?,
                detail: r.get(11)?,
                error: r.get(12)?,
            })
        })?;
        rows.collect::<Result<_, _>>().map_err(Into::into)
    }

    /// [`ActionCounts`] of each run of `run_ids` that has a journal.
    pub fn hook_action_counts(
        &self,
        run_ids: &[&str],
    ) -> Result<HashMap<String, ActionCounts>, DbError> {
        let conn = self.conn()?;
        let mut counts: HashMap<String, ActionCounts> = HashMap::new();
        // SQLite caps the parameters of one statement.
        for chunk in run_ids.chunks(500) {
            let mut stmt = conn.prepare(&format!(
                "SELECT run_id, action, outcome, COUNT(*) FROM hook_actions
                 WHERE parent_id IS NULL AND run_id IN ({})
                 GROUP BY run_id, action, outcome",
                vec!["?"; chunk.len()].join(", ")
            ))?;
            let mut rows = stmt.query(params_from_iter(chunk))?;
            while let Some(r) = rows.next()? {
                let run = counts.entry(r.get(0)?).or_default();
                let n: i64 = r.get(3)?;
                match ActionOutcome::parse(&r.get::<_, String>(2)?) {
                    ActionOutcome::Done => *run.action_counts.entry(r.get(1)?).or_default() += n,
                    ActionOutcome::Refused => run.actions_refused += n,
                    ActionOutcome::Failed => run.actions_failed += n,
                    ActionOutcome::Pending | ActionOutcome::Unchanged => {}
                }
            }
        }
        Ok(counts)
    }
}
