use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::connector::Connector;
use crate::db::Database;
use crate::hooks::HookRunner;

use super::lock::FileLock;
use super::shutdown::ShutdownHandler;
use super::supervise::{supervise, Backoff, SuperviseEvent};

/// How long shutdown waits for killed hook agents to be logged. Shorter
/// than the forced exit after a signal.
const HOOK_SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

pub struct SyncEngine {
    connectors: Vec<Arc<dyn Connector>>,
    db: Arc<Database>,
    hook_runner: Option<Arc<HookRunner>>,
    lock_path: std::path::PathBuf,
    store_path: std::path::PathBuf,
    scheduled_max_late: Duration,
}

impl SyncEngine {
    pub fn new(
        connectors: Vec<Arc<dyn Connector>>,
        db: Arc<Database>,
        store_path: &Path,
        hook_runner: Option<Arc<HookRunner>>,
    ) -> Self {
        Self {
            connectors,
            db,
            hook_runner,
            lock_path: store_path.join("LOCK"),
            store_path: store_path.to_path_buf(),
            scheduled_max_late: Duration::from_secs(3600),
        }
    }

    /// How late a scheduled message may still leave (default: one hour).
    pub fn with_scheduled_max_late(mut self, max_late: Duration) -> Self {
        self.scheduled_max_late = max_late;
        self
    }

    /// Run every connector until `cancel` fires (or SIGINT/SIGTERM).
    ///
    /// Each connector is restarted on failure, on panic and when it stops on
    /// its own, with exponential backoff (5 s → 300 s, reset after 60 s of
    /// stable uptime). It is never given up while the daemon runs; its state
    /// is kept in the `supervisor_status` sync state.
    pub async fn run_supervised(&self, cancel: CancellationToken) -> anyhow::Result<()> {
        self.run_inner(cancel, None).await
    }

    /// Like [`run_supervised`], but reusing a lock the caller already holds.
    ///
    /// Callers that set up process-wide resources before syncing (the WhatsApp
    /// RPC endpoint, database wipes) must take the lock with [`acquire_lock`]
    /// *first*, so a second `void sync` bails out before touching anything the
    /// running daemon owns.
    pub async fn run_supervised_with_lock(
        &self,
        cancel: CancellationToken,
        lock: FileLock,
    ) -> anyhow::Result<()> {
        self.run_inner(cancel, Some(lock)).await
    }

    /// Like [`run_supervised_with_lock`], for a caller that keeps the lock
    /// across several runs (the CLI daemon restarts its connectors in-process
    /// when `config.toml` changes, without letting another instance in).
    /// Signals are the caller's too ([`ShutdownHandler`]): between two runs,
    /// nobody would listen to them.
    pub async fn run_supervised_holding(
        &self,
        cancel: CancellationToken,
        _lock: &FileLock,
    ) -> anyhow::Result<()> {
        self.run_body(cancel).await
    }

    async fn run_inner(
        &self,
        cancel: CancellationToken,
        lock: Option<FileLock>,
    ) -> anyhow::Result<()> {
        let _lock = match lock {
            Some(lock) => lock,
            None => self.acquire_lock()?,
        };
        let _signals = ShutdownHandler::install(cancel.clone());
        self.run_body(cancel).await
    }

    async fn run_body(&self, cancel: CancellationToken) -> anyhow::Result<()> {
        if self.connectors.is_empty() {
            warn!("no connectors configured, nothing to sync");
            return Ok(());
        }

        if let Some(ref runner) = self.hook_runner {
            self.db.set_hook_runner(Arc::clone(runner));
            runner.start_schedules(cancel.clone());
            let n_hooks = runner.hooks().len();
            info!(n_hooks, "hook runner attached ({n_hooks} hook(s) loaded)");
        }

        info!(
            "starting supervised sync for {} connector(s)",
            self.connectors.len()
        );

        let mut handles = Vec::new();
        // Snooze wake-ups run beside the connectors and stop with them.
        let wake_loop = tokio::spawn(super::snooze::run_wake_loop(
            Arc::clone(&self.db),
            self.connectors.clone(),
            cancel.clone(),
            || chrono::Utc::now().timestamp(),
        ));
        let sender = super::scheduled::Sender {
            db: Arc::clone(&self.db),
            connectors: self.connectors.clone(),
            store: self.store_path.clone(),
            max_late: i64::try_from(self.scheduled_max_late.as_secs()).unwrap_or(i64::MAX),
            clock: crate::remote_changes::unix_now,
        }
        .start(cancel.clone());
        for conn in &self.connectors {
            let db = Arc::clone(&self.db);
            let cancel = cancel.clone();
            let conn = Arc::clone(conn);

            let handle = tokio::spawn(async move {
                supervise_connector(conn, db, cancel).await;
            });
            handles.push(handle);
        }

        for handle in handles {
            handle.await.ok();
        }
        wake_loop.abort();
        // It ends by itself once cancelled; without any connector left, stop it.
        if !cancel.is_cancelled() {
            sender.abort();
        }
        sender.await.ok();

        // Kill running hook agents and wait for their log rows, so a stopped
        // daemon leaves no orphan agent behind.
        if let Some(ref runner) = self.hook_runner {
            if !runner.shutdown(HOOK_SHUTDOWN_GRACE).await {
                warn!("hook tasks still running after {HOOK_SHUTDOWN_GRACE:?}, exiting anyway");
            }
        }

        info!("all syncs stopped");
        Ok(())
    }

    /// Take the single-instance lock without starting any sync.
    pub fn acquire_lock(&self) -> anyhow::Result<FileLock> {
        FileLock::acquire(&self.lock_path)
    }
}

/// sync_state key holding the supervisor's view of a connector, shown by
/// `void sync --status`.
pub const SUPERVISOR_STATUS_KEY: &str = "supervisor_status";

async fn supervise_connector(
    conn: Arc<dyn Connector>,
    db: Arc<Database>,
    cancel: CancellationToken,
) {
    let connection_id = conn.connection_id().to_string();
    let connector_type = conn.connector_type();
    let name = format!("{connector_type}:{connection_id}");
    if let Some(identity) = conn.own_identity() {
        if let Err(e) = db.learn_identity(&connection_id, &connector_type.to_string(), &identity) {
            warn!(connection_id = %connection_id, error = %e, "cannot record the account's own ids");
        }
    }
    let status_db = Arc::clone(&db);
    let status_id = connection_id.clone();
    let mut failing_since: Option<i64> = None;
    let task = {
        let cancel = cancel.clone();
        move || {
            let conn = Arc::clone(&conn);
            let db = Arc::clone(&db);
            let cancel = cancel.clone();
            async move {
                super::missed_something(&db, conn.connection_id());
                conn.start_sync(db, cancel).await
            }
        }
    };
    supervise(&name, cancel, Backoff::default(), task, |event| {
        let now = chrono::Utc::now();
        let status = match event {
            SuperviseEvent::Started { failures: 0, .. } => {
                format!("starting at {}", now.to_rfc3339())
            }
            SuperviseEvent::Started { .. } => return,
            SuperviseEvent::Stable => {
                failing_since = None;
                format!("running since {}", now.to_rfc3339())
            }
            SuperviseEvent::Failed {
                failures,
                error,
                retry_in,
            } => {
                eprintln!("[{name}] sync error, restarting in {retry_in:?}: {error}");
                let since = *failing_since.get_or_insert(now.timestamp());
                let since = chrono::DateTime::from_timestamp(since, 0).unwrap_or(now);
                format!(
                    "failing since {} ({failures} consecutive failure(s), retry in {}s): {error}",
                    since.to_rfc3339(),
                    retry_in.as_secs()
                )
            }
            SuperviseEvent::Stopped => format!("stopped at {}", now.to_rfc3339()),
        };
        if let Err(e) = status_db.set_sync_state(&status_id, SUPERVISOR_STATUS_KEY, &status) {
            warn!(connection_id = %status_id, error = %e, "cannot record connector status");
        }
    })
    .await;
}
