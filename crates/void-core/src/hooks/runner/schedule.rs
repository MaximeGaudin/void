use std::str::FromStr;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use super::super::model::{Hook, Trigger};
use super::super::placeholders::expand_placeholders;
use super::run::{run_and_log, TriggerKind};
use super::{HookRunner, InFlight};

/// Longest single sleep of a schedule task before it re-reads the clock.
pub(crate) const MAX_SLEEP_STEP: std::time::Duration = std::time::Duration::from_secs(30);

/// A slot that passed while the machine was asleep still runs when the
/// machine wakes up within this delay; later than that it is skipped (a
/// morning digest is not sent in the evening). Same tolerance as
/// `void doctor`'s missed-run check.
pub(crate) const MISSED_SLOT_GRACE: chrono::Duration = chrono::Duration::hours(1);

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
            let Some(next) = (self.cron_zone)(&cron, now) else {
                error!(hook = %hook_name, "cron expression has no future occurrence");
                break;
            };

            info!(hook = %hook_name, next = %next, "next execution in {}s", (next - now).num_seconds());

            // Sleep in short steps and re-read the wall clock: tokio's
            // monotonic clock stops while the machine is suspended, so one
            // long sleep would fire late by the time spent asleep.
            loop {
                let remaining = next - self.clock.now();
                let Ok(remaining) = remaining.to_std() else {
                    break;
                };
                if remaining.is_zero() {
                    break;
                }
                tokio::select! {
                    _ = tokio::time::sleep(remaining.min(MAX_SLEEP_STEP)) => {}
                    _ = cancel.cancelled() => break,
                    _ = self.cancel.cancelled() => break,
                }
            }
            if cancel.is_cancelled() || self.cancel.is_cancelled() {
                break;
            }

            let late = self.clock.now() - next;
            if late > MISSED_SLOT_GRACE {
                warn!(
                    hook = %hook_name,
                    slot = %next,
                    "skipping scheduled run missed by {} min (machine asleep?)",
                    late.num_minutes()
                );
                crate::status!(
                    "[hook] {hook_name}: skipped the {} run, missed by {} min",
                    next.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M"),
                    late.num_minutes()
                );
                continue;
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
