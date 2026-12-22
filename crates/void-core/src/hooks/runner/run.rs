//! Run one hook execution and record its outcome: the single place shared by
//! `new_message` and `schedule` triggers.

use tracing::{error, info, warn};

use crate::db::Database;

use super::super::execute::{execute_hook_blocking, HookExecOptions, HookExecResult};
use super::super::model::{Hook, HookLogInsert};

/// What fired the hook, as stored in `hook_logs.trigger_type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TriggerKind {
    NewMessage,
    Schedule,
}

impl TriggerKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::NewMessage => "new_message",
            Self::Schedule => "schedule",
        }
    }
}

/// Result of one attempt to run a hook.
pub(crate) enum Outcome {
    /// The agent ran (successfully or not).
    Ran(HookExecResult),
    /// The agent could not be run at all (spawn error, panic, …).
    Crashed(String),
}

/// Execute `hook` with an already expanded `prompt`, print the status lines
/// and write one `hook_logs` row.
pub(crate) async fn run_and_log(
    hook: &Hook,
    prompt: String,
    trigger: TriggerKind,
    message_id: Option<&str>,
    db: Option<&Database>,
) {
    let hook_name = hook.name.as_str();
    match message_id {
        Some(id) => crate::status!("[hook] ▶ {hook_name} triggered by {id}"),
        None => crate::status!("[hook] ▶ {hook_name} (scheduled) executing"),
    }
    info!(hook = %hook_name, trigger = trigger.as_str(), message_id, "executing hook");

    let started_at = chrono::Utc::now().timestamp();
    let start = std::time::Instant::now();
    let agent = hook.agent.clone();
    let max_turns = hook.max_turns;
    let exec_opts = HookExecOptions {
        extra_args: hook.extra_args.clone(),
        hook_name: hook.name.clone(),
    };
    let outcome = match tokio::task::spawn_blocking(move || {
        execute_hook_blocking(&agent, &prompt, max_turns, &exec_opts)
    })
    .await
    {
        Ok(Ok(exec)) => Outcome::Ran(exec),
        Ok(Err(e)) => Outcome::Crashed(format!("crashed — {e}")),
        Err(e) => Outcome::Crashed(format!("panicked — {e}")),
    };
    let duration_ms = start.elapsed().as_millis() as i64;
    report(hook_name, duration_ms, &outcome);

    let Some(db) = db else { return };
    let mut insert = HookLogInsert {
        hook_name,
        trigger_type: trigger.as_str(),
        started_at,
        duration_ms,
        success: false,
        result: None,
        error: None,
        message_id,
        input_prompt: None,
        raw_output: None,
    };
    match &outcome {
        Outcome::Ran(exec) => {
            insert.success = exec.success;
            insert.result = Some(&exec.result_summary);
            insert.error = exec.error.as_deref();
            insert.input_prompt = Some(&exec.input_prompt);
            insert.raw_output = Some(&exec.raw_output);
        }
        Outcome::Crashed(reason) => insert.error = Some(reason),
    }
    if let Err(e) = db.insert_hook_log(&insert) {
        warn!(hook = %hook_name, error = %e, "cannot record hook execution in hook_logs");
    }
}

fn report(hook_name: &str, duration_ms: i64, outcome: &Outcome) {
    let secs = duration_ms as f64 / 1000.0;
    match outcome {
        Outcome::Ran(exec) if exec.success => {
            let summary: String = exec.result_summary.chars().take(200).collect();
            crate::status!("[hook] ✓ {hook_name} completed in {secs:.1}s — {summary}");
            info!(hook = %hook_name, duration_ms, "hook completed: {summary}");
        }
        Outcome::Ran(exec) => {
            let err = exec.error.as_deref().unwrap_or("unknown error");
            crate::status!("[hook] ✗ {hook_name} failed in {secs:.1}s — {err}");
            error!(hook = %hook_name, duration_ms, "hook failed: {err}");
        }
        Outcome::Crashed(reason) => {
            crate::status!("[hook] ✗ {hook_name} {reason}");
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
            agent: agent.into(),
            extra_args: Vec::new(),
            active_window: None,
            trigger: Trigger::NewMessage { connector: None },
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
        )
        .await;

        let logs = db.list_hook_logs(10).unwrap();
        assert_eq!(logs.len(), 1);
        let log = &logs[0];
        assert_eq!(log.hook_name, "triage");
        assert_eq!(log.trigger_type, "new_message");
        assert_eq!(log.message_id.as_deref(), Some("m1"));
        assert!(!log.success);
        assert!(log
            .error
            .as_deref()
            .is_some_and(|e| e.contains("refusing to run hook")));
    }
}
