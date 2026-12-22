use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::connector::Connector;
use crate::db::Database;
use crate::hooks::HookRunner;

use super::lock::FileLock;
use super::supervise::{supervise, Backoff, SuperviseEvent};

/// How long shutdown waits for killed hook agents to be logged. Shorter
/// than the 30 s forced exit after a signal.
const HOOK_SHUTDOWN_GRACE: Duration = Duration::from_secs(15);

pub struct SyncEngine {
    connectors: Vec<Arc<dyn Connector>>,
    db: Arc<Database>,
    hook_runner: Option<Arc<HookRunner>>,
    lock_path: std::path::PathBuf,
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
        }
    }

    /// Run all connector syncs concurrently until cancelled or interrupted.
    /// Connectors that fail are **not** restarted — use [`run_supervised`] for
    /// automatic restart with backoff.
    pub async fn run(&self, cancel: CancellationToken) -> anyhow::Result<()> {
        self.run_inner(cancel, false, None).await
    }

    /// Like [`run`], but each connector is restarted on failure, on panic and
    /// when it stops on its own, with exponential backoff (5 s → 300 s, reset
    /// after 60 s of stable uptime). It is never given up while the daemon
    /// runs; its state is kept in the `supervisor_status` sync state.
    pub async fn run_supervised(&self, cancel: CancellationToken) -> anyhow::Result<()> {
        self.run_inner(cancel, true, None).await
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
        self.run_inner(cancel, true, Some(lock)).await
    }

    async fn run_inner(
        &self,
        cancel: CancellationToken,
        supervised: bool,
        lock: Option<FileLock>,
    ) -> anyhow::Result<()> {
        let _lock = match lock {
            Some(lock) => lock,
            None => self.acquire_lock()?,
        };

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
            "starting {} sync for {} connector(s)",
            if supervised { "supervised" } else { "one-shot" },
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
        for conn in &self.connectors {
            let db = Arc::clone(&self.db);
            let cancel = cancel.clone();
            let conn = Arc::clone(conn);

            let handle = if supervised {
                tokio::spawn(async move {
                    supervise_connector(conn, db, cancel).await;
                })
            } else {
                tokio::spawn(async move {
                    let connection_id = conn.connection_id().to_string();
                    let connector_type = conn.connector_type();
                    info!(%connection_id, %connector_type, "starting sync");
                    match conn.start_sync(db, cancel).await {
                        Ok(()) => info!(%connection_id, %connector_type, "sync stopped"),
                        Err(e) => error!(%connection_id, %connector_type, "sync error: {e}"),
                    }
                })
            };
            handles.push(handle);
        }

        let (shutdown_done_tx, shutdown_done_rx) = tokio::sync::oneshot::channel::<()>();

        let cancel_on_signal = cancel.clone();
        tokio::spawn(async move {
            let signal = wait_for_shutdown_signal().await;
            eprintln!("\nShutting down gracefully... (press Ctrl+C again to force quit)");
            info!(signal, "received shutdown signal, shutting down...");
            cancel_on_signal.cancel();

            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    eprintln!("\nForce exiting.");
                    std::process::exit(1);
                }
                _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {
                    eprintln!("Graceful shutdown timed out, force exiting.");
                    std::process::exit(1);
                }
                _ = shutdown_done_rx => {}
            }
        });

        for handle in handles {
            handle.await.ok();
        }
        wake_loop.abort();

        // Kill running hook agents and wait for their log rows, so a stopped
        // daemon leaves no orphan agent behind.
        if let Some(ref runner) = self.hook_runner {
            if !runner.shutdown(HOOK_SHUTDOWN_GRACE).await {
                warn!("hook tasks still running after {HOOK_SHUTDOWN_GRACE:?}, exiting anyway");
            }
        }

        drop(shutdown_done_tx);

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
    let status_db = Arc::clone(&db);
    let status_id = connection_id.clone();
    let mut failing_since: Option<i64> = None;
    let task = {
        let cancel = cancel.clone();
        move || {
            let conn = Arc::clone(&conn);
            let db = Arc::clone(&db);
            let cancel = cancel.clone();
            async move { conn.start_sync(db, cancel).await }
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

/// Wait for either SIGINT (Ctrl+C) or SIGTERM and return which signal fired.
async fn wait_for_shutdown_signal() -> &'static str {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm =
            signal(SignalKind::terminate()).expect("failed to install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => "SIGINT (Ctrl+C)",
            _ = sigterm.recv() => "SIGTERM",
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to listen for ctrl_c");
        "SIGINT (Ctrl+C)"
    }
}
