use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::connector::Connector;
use crate::db::Database;

use super::lock::FileLock;
use super::supervise::{supervise, Backoff, SuperviseEvent};

pub struct SyncEngine {
    connectors: Vec<Arc<dyn Connector>>,
    db: Arc<Database>,
    /// See [`Self::with_configured`].
    configured: Vec<String>,
    /// See [`Self::with_unhealthy`].
    unhealthy: HashSet<String>,
    store_path: PathBuf,
    scheduled_max_late: Duration,
}

/// Ids of the connectors whose health check has not passed yet.
pub(super) type Unhealthy = Arc<Mutex<HashSet<String>>>;

/// Longest health check of a connector that failed the previous one.
const HEALTH_CHECK_LIMIT: Duration = Duration::from_secs(30);

impl SyncEngine {
    pub fn new(connectors: Vec<Arc<dyn Connector>>, db: Arc<Database>, store_path: &Path) -> Self {
        Self {
            connectors,
            db,
            configured: Vec::new(),
            unhealthy: HashSet::new(),
            store_path: store_path.to_path_buf(),
            scheduled_max_late: Duration::from_secs(3600),
        }
    }

    /// Ids of the connectors that failed their health check: they sync once
    /// it passes. It is tried again with the same backoff as a sync.
    pub fn with_unhealthy(mut self, ids: HashSet<String>) -> Self {
        self.unhealthy = ids;
        self
    }

    /// Ids of every connection of the config, those not synced now included:
    /// their snoozes wait until they are.
    pub fn with_configured(mut self, ids: Vec<String>) -> Self {
        self.configured = ids;
        self
    }

    /// How late a scheduled message may still leave (default: one hour).
    pub fn with_scheduled_max_late(mut self, max_late: Duration) -> Self {
        self.scheduled_max_late = max_late;
        self
    }

    /// Run every connector until `cancel` fires.
    ///
    /// Each connector is restarted on failure, on panic and when it stops on
    /// its own, with exponential backoff (5 s → 300 s, reset after 60 s of
    /// stable uptime). It is never given up while the daemon runs; its state
    /// is kept in the `supervisor_status` sync state.
    ///
    /// The caller holds the lock of the store across several runs (the daemon
    /// restarts its connectors in-process when `config.toml` changes, without
    /// letting another instance in). Hooks and signals are the caller's too
    /// ([`ShutdownHandler`](super::ShutdownHandler)): between two runs, nobody
    /// would listen to them.
    pub async fn run_supervised(&self, cancel: CancellationToken, _lock: &FileLock) {
        info!(
            "starting supervised sync for {} connector(s)",
            self.connectors.len()
        );

        let unhealthy: Unhealthy = Arc::new(Mutex::new(self.unhealthy.clone()));
        let mut handles = Vec::new();
        // Snooze wake-ups run beside the connectors and stop with them.
        let idle: HashSet<String> = self
            .configured
            .iter()
            .filter(|id| !self.connectors.iter().any(|c| c.connection_id() == *id))
            .cloned()
            .collect();
        let wake_loop = tokio::spawn(super::snooze::run_wake_loop(
            Arc::clone(&self.db),
            self.connectors.clone(),
            {
                let unhealthy = Arc::clone(&unhealthy);
                move |id| idle.contains(id) || lock(&unhealthy).contains(id)
            },
            cancel.clone(),
            || chrono::Utc::now().timestamp(),
        ));
        let sender = super::scheduled::Sender {
            db: Arc::clone(&self.db),
            connectors: self.connectors.clone(),
            store: self.store_path.clone(),
            max_late: i64::try_from(self.scheduled_max_late.as_secs()).unwrap_or(i64::MAX),
            clock: crate::remote_changes::unix_now,
            unhealthy: Arc::clone(&unhealthy),
            last_look: super::scheduled::LastLook::default(),
        }
        .start(cancel.clone());
        for conn in &self.connectors {
            let db = Arc::clone(&self.db);
            let cancel = cancel.clone();
            let conn = Arc::clone(conn);

            let unhealthy = Arc::clone(&unhealthy);

            let handle = tokio::spawn(async move {
                supervise_connector(conn, db, cancel, unhealthy).await;
            });
            handles.push(handle);
        }

        for handle in handles {
            handle.await.ok();
        }
        // Without connectors, snoozes still end.
        cancel.cancelled().await;
        wake_loop.abort();
        sender.await.ok();

        info!("all syncs stopped");
    }
}

/// sync_state key holding the supervisor's view of a connector, shown by
/// `void sync status`.
pub const SUPERVISOR_STATUS_KEY: &str = "supervisor_status";

pub(super) fn lock(unhealthy: &Unhealthy) -> MutexGuard<'_, HashSet<String>> {
    unhealthy.lock().unwrap_or_else(|e| e.into_inner())
}

/// Return once `conn` works, or why it does not.
async fn check_health(conn: &dyn Connector) -> anyhow::Result<()> {
    let status = tokio::time::timeout(HEALTH_CHECK_LIMIT, conn.health_check())
        .await
        .map_err(|_| anyhow::anyhow!("health check: no answer in {HEALTH_CHECK_LIMIT:?}"))??;
    if !status.ok {
        anyhow::bail!("{}", status.message);
    }
    Ok(())
}

async fn supervise_connector(
    conn: Arc<dyn Connector>,
    db: Arc<Database>,
    cancel: CancellationToken,
    unhealthy: Unhealthy,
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
            let unhealthy = Arc::clone(&unhealthy);
            async move {
                let id = conn.connection_id();
                super::missed_something(&db, id);
                if lock(&unhealthy).contains(id) {
                    // Stopping does not wait for the network.
                    match cancel
                        .run_until_cancelled(check_health(conn.as_ref()))
                        .await
                    {
                        Some(checked) => checked?,
                        None => return Ok(()),
                    }
                    lock(&unhealthy).remove(id);
                    // Its due snoozes were waiting.
                    super::notify_snooze_activity();
                }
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
