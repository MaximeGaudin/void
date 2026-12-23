//! Run one hook execution and record its outcome: the single place shared by
//! `new_message` and `schedule` triggers and `void hook test`.

use tracing::{error, info, warn};

use crate::db::Database;

use tokio_util::sync::CancellationToken;

use super::super::execute::HookExecResult;
use super::super::model::{Hook, HookRunStart};
use super::HookExecutor;

/// What fired the hook, as stored in `hook_logs.trigger_type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerKind {
    NewMessage,
    Schedule,
    /// `void hook test`.
    Test,
}

impl TriggerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NewMessage => "new_message",
            Self::Schedule => "schedule",
            Self::Test => "test",
        }
    }
}

/// Execute `hook` with an already expanded `prompt` and print the status lines
/// (daemon triggers).
pub(crate) async fn run_and_log(
    hook: &Hook,
    prompt: String,
    trigger: TriggerKind,
    message_id: Option<&str>,
    db: Option<&Database>,
    executor: &dyn HookExecutor,
    cancel: &CancellationToken,
) {
    let hook_name = hook.name.as_str();
    match message_id {
        Some(id) => crate::status!("[hook] ▶ {hook_name} triggered by {id}"),
        None => crate::status!("[hook] ▶ {hook_name} (scheduled) executing"),
    }
    info!(hook = %hook_name, trigger = trigger.as_str(), message_id, "executing hook");
    let start = std::time::Instant::now();
    let outcome = run_recorded(hook, &prompt, trigger, message_id, db, executor, cancel).await;
    report(hook_name, start.elapsed().as_millis() as i64, &outcome);
}

/// Execute `hook` and record the run in `hook_logs`: as `running` before the
/// agent starts, with its outcome afterwards. A store that cannot be written
/// does not stop the run. `Err` when the agent could not be run at all.
pub async fn run_recorded(
    hook: &Hook,
    prompt: &str,
    trigger: TriggerKind,
    message_id: Option<&str>,
    db: Option<&Database>,
    executor: &dyn HookExecutor,
    cancel: &CancellationToken,
) -> anyhow::Result<HookExecResult> {
    let run_id = uuid::Uuid::new_v4().to_string();
    let warn_unrecorded = |e| warn!(hook = %hook.name, error = %e, "cannot record hook execution");
    if let Some(db) = db {
        let started = db.start_hook_run(&HookRunStart {
            run_id: &run_id,
            hook_name: &hook.name,
            trigger_type: trigger.as_str(),
            started_at: chrono::Utc::now().timestamp(),
            message_id,
            input_prompt: prompt,
        });
        started.unwrap_or_else(warn_unrecorded);
    }
    let start = std::time::Instant::now();
    let result = executor.execute(hook, prompt, &run_id, cancel).await;
    if let Some(db) = db {
        let duration_ms = start.elapsed().as_millis() as i64;
        db.finish_hook_run(&run_id, duration_ms, &result)
            .unwrap_or_else(warn_unrecorded);
    }
    result
}

fn report(hook_name: &str, duration_ms: i64, outcome: &anyhow::Result<HookExecResult>) {
    let secs = duration_ms as f64 / 1000.0;
    match outcome {
        Ok(exec) if exec.success() => {
            let summary: String = exec.result_summary.chars().take(200).collect();
            crate::status!("[hook] ✓ {hook_name} completed in {secs:.1}s — {summary}");
            info!(hook = %hook_name, duration_ms, "hook completed: {summary}");
        }
        Ok(exec) => {
            let err = exec.error.as_deref().unwrap_or("unknown error");
            crate::status!("[hook] ✗ {hook_name} failed in {secs:.1}s — {err}");
            error!(hook = %hook_name, duration_ms, "hook failed: {err}");
        }
        Err(reason) => {
            crate::status!("[hook] ✗ {hook_name} crashed — {reason}");
            error!(hook = %hook_name, "hook execution error: {reason}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::model::{PromptConfig, Trigger};

    fn hook(agent: &str) -> Hook {
        Hook {
            name: "triage".into(),
            enabled: true,
            max_turns: 1,
            timeout_secs: 0,
            max_message_age_secs: 3600,
            agent: agent.into(),
            extra_args: Vec::new(),
            runner: Default::default(),
            active_window: None,
            permissions: Default::default(),
            trigger: Trigger::new_message(None),
            prompt: PromptConfig { text: "p".into() },
        }
    }

    #[tokio::test]
    async fn crashed_run_is_logged_as_failure() {
        let db = Database::open_in_memory().unwrap();
        run_and_log(
            &hook("./not-allowed"),
            "p".into(),
            TriggerKind::NewMessage,
            Some("m1"),
            Some(&db),
            &super::super::AgentExecutor::default(),
            &CancellationToken::new(),
        )
        .await;

        let logs = db
            .list_hook_logs(&crate::hooks::HookLogQuery {
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(logs.len(), 1);
        let log = &logs[0];
        assert_eq!(log.hook_name, "triage");
        assert_eq!(log.trigger_type, "new_message");
        assert_eq!(log.message_id.as_deref(), Some("m1"));
        assert!(!log.success);
        assert_eq!(log.status, crate::hooks::RunStatus::Failed);
        assert!(log
            .error
            .as_deref()
            .is_some_and(|e| e.contains("refusing to run hook")));
    }
}
