use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use tokio::sync::{Notify, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::db::Database;

use super::execute::{execute_hook, HookExecOptions, HookExecResult};
use super::model::Hook;

/// Runs a hook's agent. The daemon uses [`AgentExecutor`]; tests inject a
/// recording executor so the runner's decisions can be checked without
/// spawning processes.
#[async_trait]
pub trait HookExecutor: Send + Sync {
    async fn execute(
        &self,
        hook: &Hook,
        prompt: &str,
        cancel: &CancellationToken,
    ) -> anyhow::Result<HookExecResult>;
}

/// Spawns the hook's agent CLI (see [`execute_hook`]).
pub struct AgentExecutor;

#[async_trait]
impl HookExecutor for AgentExecutor {
    async fn execute(
        &self,
        hook: &Hook,
        prompt: &str,
        cancel: &CancellationToken,
    ) -> anyhow::Result<HookExecResult> {
        let opts = HookExecOptions {
            extra_args: hook.extra_args.clone(),
            hook_name: hook.name.clone(),
            timeout: hook.timeout(),
        };
        execute_hook(&hook.agent, prompt, hook.max_turns, &opts, cancel).await
    }
}

/// Wall clock used for cron slots, active windows and message age.
pub trait Clock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}

/// The system wall clock.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

pub(crate) const MAX_CONCURRENT_HOOKS: usize = 2;

pub struct HookRunner {
    hooks: Vec<Hook>,
    semaphore: Arc<Semaphore>,
    db: Option<Arc<Database>>,
    /// Cancelled by [`HookRunner::shutdown`]: kills running agents.
    cancel: CancellationToken,
    in_flight: Arc<InFlight>,
    executor: Arc<dyn HookExecutor>,
    clock: Arc<dyn Clock>,
}

impl HookRunner {
    pub fn new(hooks: Vec<Hook>) -> Self {
        Self {
            hooks,
            semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_HOOKS)),
            db: None,
            cancel: CancellationToken::new(),
            in_flight: Arc::new(InFlight::default()),
            executor: Arc::new(AgentExecutor),
            clock: Arc::new(SystemClock),
        }
    }

    /// Replace the agent executor (tests, embedding).
    pub fn with_executor(mut self, executor: Arc<dyn HookExecutor>) -> Self {
        self.executor = executor;
        self
    }

    /// Replace the wall clock (tests).
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn with_db(mut self, db: Arc<Database>) -> Self {
        self.db = Some(db);
        self
    }

    pub fn hooks(&self) -> &[Hook] {
        &self.hooks
    }

    /// Stop accepting work, kill running agents and wait (at most `grace`)
    /// for their outcome to be written to `hook_logs`.
    ///
    /// Returns `true` when every hook task finished within `grace`.
    pub async fn shutdown(&self, grace: Duration) -> bool {
        self.cancel.cancel();
        tokio::time::timeout(grace, self.in_flight.wait_idle())
            .await
            .is_ok()
    }

    /// Wait (at most `limit`) until no hook task is running.
    #[cfg(test)]
    pub(crate) async fn in_flight_idle(&self, limit: Duration) -> bool {
        tokio::time::timeout(limit, self.in_flight.wait_idle())
            .await
            .is_ok()
    }

    /// Spawn a hook task that [`shutdown`](Self::shutdown) waits for.
    fn spawn_tracked<F>(&self, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let guard = InFlight::enter(&self.in_flight);
        tokio::spawn(async move {
            let _guard = guard;
            fut.await;
        });
    }
}

/// Count of running hook tasks, with a wake-up when it drops to zero.
#[derive(Default)]
struct InFlight {
    count: AtomicUsize,
    idle: Notify,
}

impl InFlight {
    fn enter(this: &Arc<Self>) -> InFlightGuard {
        this.count.fetch_add(1, Ordering::SeqCst);
        InFlightGuard(Arc::clone(this))
    }

    async fn wait_idle(&self) {
        loop {
            let notified = self.idle.notified();
            if self.count.load(Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
        }
    }
}

struct InFlightGuard(Arc<InFlight>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.0.count.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.idle.notify_waiters();
        }
    }
}

mod on_message;
mod run;
mod schedule;
#[cfg(test)]
mod tests;
