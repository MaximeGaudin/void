//! A hook runner whose only `new_message` hook counts its runs, for tests
//! that check which stored messages fire hooks (connector backfills, bulk
//! imports) without spawning an agent.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::hooks::{Hook, HookExecResult, HookExecutor, HookRunner, Trigger};

/// Records the message id of every hook run.
#[derive(Default)]
pub struct CountingExecutor {
    message_ids: Mutex<Vec<String>>,
}

impl CountingExecutor {
    /// Message ids the hook ran for, after the queue has settled (no new run
    /// for 200 ms, at most 5 s).
    pub async fn settled_runs(&self) -> Vec<String> {
        let mut last = usize::MAX;
        for _ in 0..25 {
            let now = self.message_ids.lock().unwrap().len();
            if now == last {
                break;
            }
            last = now;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        self.message_ids.lock().unwrap().clone()
    }
}

#[async_trait]
impl HookExecutor for CountingExecutor {
    async fn execute(
        &self,
        _hook: &Hook,
        prompt: &str,
        _run_id: &str,
        _cancel: &CancellationToken,
    ) -> anyhow::Result<HookExecResult> {
        self.message_ids.lock().unwrap().push(prompt.to_string());
        Ok(HookExecResult {
            input_prompt: prompt.to_string(),
            raw_output: String::new(),
            result_summary: "ok".into(),
            status: crate::hooks::RunStatus::Success,
            error: None,
        })
    }
}

/// A runner with one enabled `new_message` hook for every connector and any
/// message age, whose prompt is the message id. Attach it with
/// `Database::set_hook_runner`.
pub fn counting_hook_runner() -> (Arc<HookRunner>, Arc<CountingExecutor>) {
    let mut hook = Hook::new("count", Trigger::new_message(None), "{message_id}");
    hook.max_message_age_secs = 0;
    let executor = Arc::new(CountingExecutor::default());
    let runner = HookRunner::new(vec![hook]).with_executor(executor.clone());
    (Arc::new(runner), executor)
}
