use std::str::FromStr;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use tracing::{error, info};

use super::super::model::Trigger;
use super::super::placeholders::expand_placeholders;
use super::run::{run_and_log, TriggerKind};
use super::{HookRunner, InFlight};

impl HookRunner {
    /// Spawn scheduler tasks for all cron-based hooks.
    pub fn start_schedules(self: &Arc<Self>, cancel: CancellationToken) {
        let schedule_hooks: Vec<_> = self
            .hooks
            .iter()
            .filter(|h| h.enabled && matches!(h.trigger, Trigger::Schedule { .. }))
            .cloned()
            .collect();

        for hook in schedule_hooks {
            let cancel = cancel.clone();
            let sem = Arc::clone(&self.semaphore);
            let hook_name = hook.name.clone();
            let db = self.db.clone();
            let runner_cancel = self.cancel.clone();
            let in_flight = Arc::clone(&self.in_flight);

            let cron_expr = match &hook.trigger {
                Trigger::Schedule { cron } => cron.clone(),
                _ => unreachable!(),
            };

            let cron = match croner::Cron::from_str(&cron_expr) {
                Ok(c) => c,
                Err(e) => {
                    error!(hook = %hook_name, cron = %cron_expr, "invalid cron expression: {e}");
                    continue;
                }
            };

            info!(hook = %hook_name, cron = %cron_expr, "scheduled hook registered");

            tokio::spawn(async move {
                loop {
                    let now = chrono::Utc::now();
                    let next = match cron.find_next_occurrence(&now, false) {
                        Ok(next) => next,
                        Err(e) => {
                            error!(hook = %hook_name, "cannot find next cron occurrence: {e}");
                            break;
                        }
                    };

                    let delay = (next - now)
                        .to_std()
                        .unwrap_or(std::time::Duration::from_secs(60));
                    info!(hook = %hook_name, next = %next, "next execution in {}s", delay.as_secs());

                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {}
                        _ = cancel.cancelled() => {
                            info!(hook = %hook_name, "scheduler cancelled");
                            break;
                        }
                        _ = runner_cancel.cancelled() => break,
                    }

                    if cancel.is_cancelled() || runner_cancel.is_cancelled() {
                        break;
                    }

                    if let Some(ref window) = hook.active_window {
                        if !window.is_active_now() {
                            info!(hook = %hook_name, "skipping scheduled hook: outside active window");
                            continue;
                        }
                    }

                    let _running = InFlight::enter(&in_flight);
                    let permit = tokio::select! {
                        permit = sem.acquire() => permit,
                        _ = runner_cancel.cancelled() => break,
                    };
                    let Ok(_permit) = permit else { break };
                    let prompt = expand_placeholders(&hook.prompt.text, None);
                    run_and_log(
                        &hook,
                        prompt,
                        TriggerKind::Schedule,
                        None,
                        db.as_deref(),
                        &runner_cancel,
                    )
                    .await;
                }
            });
        }
    }
}
