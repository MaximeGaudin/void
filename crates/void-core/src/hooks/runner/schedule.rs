use std::collections::HashMap;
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

/// The tasks that wait for the next slot, by hook name and cron expression.
/// Nothing else of the hook is kept: a task reads it again at each slot, so
/// another change to it, or to another hook, leaves the task alone and no
/// slot is lost.
#[derive(Default)]
pub(super) struct Schedules {
    /// Parent of the tasks (the engine's token), set by `start_schedules`.
    parent: Option<CancellationToken>,
    tasks: HashMap<(String, String), CancellationToken>,
}

impl HookRunner {
    /// Spawn scheduler tasks for all cron-based hooks, and follow changes to
    /// the hooks directory until `cancel` fires.
    pub fn start_schedules(self: &Arc<Self>, cancel: CancellationToken) {
        {
            let mut schedules = self.schedules.lock().expect("schedules lock");
            for (_, task) in schedules.tasks.drain() {
                task.cancel();
            }
            schedules.parent = Some(cancel.clone());
        }
        self.update_schedules();
        self.spawn_reload_loop(cancel);
    }

    /// Stop the tasks of hooks that are gone, disabled or have another cron
    /// expression, and start the missing ones. No-op before
    /// `start_schedules`.
    pub(super) fn update_schedules(self: &Arc<Self>) {
        let mut schedules = self.schedules.lock().expect("schedules lock");
        let Schedules { parent, tasks } = &mut *schedules;
        let Some(parent) = parent else { return };
        let hooks = self.hooks();
        tasks.retain(|(name, cron), task| {
            let wanted = scheduled(&hooks, name, cron).is_some();
            if !wanted {
                task.cancel();
            }
            wanted
        });
        for hook in hooks.iter().filter(|h| h.enabled) {
            let Trigger::Schedule { cron: cron_expr } = &hook.trigger else {
                continue;
            };
            let key = (hook.name.clone(), cron_expr.clone());
            if tasks.contains_key(&key) {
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
            let token = parent.child_token();
            tasks.insert(key.clone(), token.clone());
            let runner = Arc::clone(self);
            tokio::spawn(runner.schedule_loop(key, cron, token));
        }
    }

    async fn schedule_loop(
        self: Arc<Self>,
        (hook_name, cron_expr): (String, String),
        cron: croner::Cron,
        cancel: CancellationToken,
    ) {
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

            let _running = InFlight::enter(&self.in_flight);
            // Skipped before it waits for the others, and checked again after.
            let Some(_) = self.due(&hook_name, &cron_expr) else {
                continue;
            };
            let permit = tokio::select! {
                permit = self.semaphore.acquire() => permit,
                _ = self.cancel.cancelled() => break,
            };
            let Ok(_permit) = permit else { break };
            let Some(hook) = self.due(&hook_name, &cron_expr) else {
                continue;
            };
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

    /// The hook of a slot that is due, as it is on disk now; `None` when it
    /// must not run any more, or not at this time.
    fn due(self: &Arc<Self>, name: &str, cron: &str) -> Option<Hook> {
        self.refresh();
        let Some(hook) = scheduled(&self.hooks(), name, cron).cloned() else {
            info!(hook = %name, "skipping scheduled hook: it was changed or removed");
            return None;
        };
        let window = hook.active_window.as_ref();
        if window.is_some_and(|w| !w.is_active_at(self.clock.now())) {
            info!(hook = %name, "skipping scheduled hook: outside active window");
            return None;
        }
        Some(hook)
    }
}

/// The enabled hook `name` that runs at `cron`.
fn scheduled<'h>(hooks: &'h [Hook], name: &str, cron: &str) -> Option<&'h Hook> {
    hooks.iter().find(|h| {
        h.enabled
            && h.name == name
            && matches!(&h.trigger, Trigger::Schedule { cron: c } if c == cron)
    })
}
