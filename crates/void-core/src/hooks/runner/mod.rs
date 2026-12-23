use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use tokio::sync::{Notify, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::db::Database;

use super::container::{self, HookCommands};
use super::execute::{execute_hook, HookExecOptions, HookExecResult};
use super::model::Hook;
use super::runner_config::Runner;

/// Runs a hook's agent. The daemon uses [`AgentExecutor`]; tests inject a
/// recording executor so the runner's decisions can be checked without
/// spawning processes.
#[async_trait]
pub trait HookExecutor: Send + Sync {
    /// `run_id` identifies the run in `hook_logs` and in its journal.
    async fn execute(
        &self,
        hook: &Hook,
        prompt: &str,
        run_id: &str,
        cancel: &CancellationToken,
    ) -> anyhow::Result<HookExecResult>;
}

/// Runs the hook's agent CLI, on this machine (see [`execute_hook`]) or in a
/// container (see [`super::container`]).
#[derive(Clone, Default)]
pub struct AgentExecutor {
    /// Config file the agent's void commands must use (absolute path).
    pub config: Option<std::path::PathBuf>,
    /// Store they must use (absolute path).
    pub store: Option<std::path::PathBuf>,
    /// Runs the void commands of agents in containers; such a hook fails
    /// without it.
    pub commands: Option<Arc<dyn HookCommands>>,
}

#[async_trait]
impl HookExecutor for AgentExecutor {
    async fn execute(
        &self,
        hook: &Hook,
        prompt: &str,
        run_id: &str,
        cancel: &CancellationToken,
    ) -> anyhow::Result<HookExecResult> {
        // Hook files can be edited by hand.
        hook.permissions
            .validate()
            .map_err(|e| anyhow::anyhow!("refusing to run hook: {e}"))?;
        if let Runner::Container(runner) = &hook.runner {
            let commands = self.commands.as_ref();
            return container::execute(hook, runner, prompt, run_id, commands, cancel).await;
        }
        let opts = HookExecOptions {
            extra_args: hook.extra_args.clone(),
            hook_name: hook.name.clone(),
            run_id: run_id.to_string(),
            config: self.config.clone(),
            store: self.store.clone(),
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

/// Agents running at the same time, all triggers together.
pub(crate) const MAX_CONCURRENT_HOOKS: usize = 2;

pub struct HookRunner {
    /// Current hook set; replaced as a whole when the directory changes.
    hooks: std::sync::RwLock<Arc<Vec<Hook>>>,
    /// Directory the hooks come from, when they are reloaded live.
    dir: Option<std::path::PathBuf>,
    fingerprint: std::sync::Mutex<reload::Fingerprint>,
    /// Parent of the schedule tasks (the engine's token), set by
    /// `start_schedules`; `schedule_token` is the current set's child token.
    schedules_parent: std::sync::Mutex<Option<CancellationToken>>,
    schedule_token: std::sync::Mutex<Option<CancellationToken>>,
    semaphore: Arc<Semaphore>,
    db: Option<Arc<Database>>,
    /// Cancelled by [`HookRunner::shutdown`]: kills running agents.
    cancel: CancellationToken,
    in_flight: Arc<InFlight>,
    executor: Arc<dyn HookExecutor>,
    clock: Arc<dyn Clock>,
    queue: on_message::Queue,
    /// Cron evaluation: local time ([`next_cron_fire`]); tests pin a zone.
    cron_zone: CronZone,
}

type CronZone = fn(&croner::Cron, DateTime<Utc>) -> Option<DateTime<Utc>>;

impl HookRunner {
    /// A runner with a fixed set of hooks.
    pub fn new(hooks: Vec<Hook>) -> Self {
        Self {
            hooks: std::sync::RwLock::new(Arc::new(hooks)),
            dir: None,
            fingerprint: Default::default(),
            schedules_parent: Default::default(),
            schedule_token: Default::default(),
            semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_HOOKS)),
            db: None,
            cancel: CancellationToken::new(),
            in_flight: Arc::new(InFlight::default()),
            executor: Arc::new(AgentExecutor::default()),
            clock: Arc::new(SystemClock),
            queue: on_message::Queue::default(),
            cron_zone: super::cron::next_cron_fire,
        }
    }

    /// A runner that loads the hooks in `dir` and follows changes to them
    /// (see [`refresh`](Self::refresh)). An empty or missing directory is
    /// fine: hooks created later are picked up.
    pub fn from_dir(dir: impl Into<std::path::PathBuf>) -> Self {
        let dir = dir.into();
        let fingerprint = reload::Fingerprint::of(&dir);
        let mut runner = Self::new(super::hook_fs::load_hooks(&dir));
        runner.fingerprint = std::sync::Mutex::new(fingerprint);
        runner.dir = Some(dir);
        runner
    }

    /// Replace the agent executor (tests, embedding).
    pub fn with_executor(mut self, executor: Arc<dyn HookExecutor>) -> Self {
        self.executor = executor;
        self
    }

    /// Evaluate cron expressions with `f` instead of local time (tests).
    #[cfg(test)]
    pub(crate) fn with_cron_zone(mut self, f: CronZone) -> Self {
        self.cron_zone = f;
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

    /// The hooks currently loaded.
    pub fn hooks(&self) -> Arc<Vec<Hook>> {
        Arc::clone(&self.hooks.read().expect("hooks lock"))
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

pub(super) struct InFlightGuard(Arc<InFlight>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.0.count.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.idle.notify_waiters();
        }
    }
}

mod on_message;
mod reload;
mod run;
mod schedule;

pub use run::{run_recorded, TriggerKind};

#[cfg(test)]
mod tests;
