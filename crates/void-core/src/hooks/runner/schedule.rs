use std::str::FromStr;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use tracing::{error, info};

use super::super::model::{Hook, Trigger};
use super::super::placeholders::expand_placeholders;
use super::run::{run_and_log, TriggerKind};
use super::{HookRunner, InFlight};

impl HookRunner {
    /// Spawn scheduler tasks for all cron-based hooks, and follow changes to
    /// the hooks directory until `cancel` fires.
    pub fn start_schedules(self: &Arc<Self>, cancel: CancellationToken) {
        *self.schedules_parent.lock().expect("schedules lock") = Some(cancel.clone());
        self.respawn_schedules();
        self.spawn_reload_loop(cancel);
    }

    /// Stop the current schedule tasks and start one per enabled schedule
    /// hook of the current set. No-op before `start_schedules`.
    pub(super) fn respawn_schedules(self: &Arc<Self>) {
        let Some(parent) = self
            .schedules_parent
            .lock()
            .expect("schedules lock")
            .clone()
        else {
            return;
        };
        let token = parent.child_token();
        if let Some(old) = self
            .schedule_token
            .lock()
            .expect("schedules lock")
            .replace(token.clone())
        {
            old.cancel();
        }

        for hook in self.hooks().iter() {
            let Trigger::Schedule { cron: cron_expr } = &hook.trigger else {
                continue;
            };
            if !hook.enabled {
                continue;
            }
            let cron = match croner::Cron::from_str(cron_expr) {
                Ok(c) => c,
                Err(e) => {
                    error!(hook = %hook.name, cron = %cron_expr, "invalid cron expression: {e}");
                    continue;
                }
            };
            info!(hook = %hook.name, cron = %cron_expr, "scheduled hook registered");
            let runner = Arc::clone(self);
            tokio::spawn(runner.schedule_loop(hook.clone(), cron, token.clone()));
        }
    }

    async fn schedule_loop(
        self: Arc<Self>,
        hook: Hook,
        cron: croner::Cron,
        cancel: CancellationToken,
    ) {
        let hook_name = hook.name.as_str();
        loop {
            let now = self.clock.now();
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
                _ = cancel.cancelled() => break,
                _ = self.cancel.cancelled() => break,
            }

            // A change on disk replaces this task: do not run the old version.
            self.refresh();
            if cancel.is_cancelled() || self.cancel.is_cancelled() {
                break;
            }

            if let Some(ref window) = hook.active_window {
                if !window.is_active_at(self.clock.now()) {
                    info!(hook = %hook_name, "skipping scheduled hook: outside active window");
                    continue;
                }
            }

            let _running = InFlight::enter(&self.in_flight);
            let permit = tokio::select! {
                permit = self.semaphore.acquire() => permit,
                _ = self.cancel.cancelled() => break,
            };
            let Ok(_permit) = permit else { break };
            let prompt = expand_placeholders(&hook.prompt.text, None);
            run_and_log(
                &hook,
                prompt,
                TriggerKind::Schedule,
                None,
                self.db.as_deref(),
                self.executor.as_ref(),
                &self.cancel,
            )
            .await;
        }
        info!(hook = %hook_name, "scheduler stopped");
    }
}
