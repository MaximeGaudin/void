use std::collections::HashSet;
use std::sync::Arc;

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
}

impl SyncEngine {
    pub fn new(connectors: Vec<Arc<dyn Connector>>, db: Arc<Database>) -> Self {
        Self {
            connectors,
            db,
            configured: Vec::new(),
        }
    }

    /// Ids of every connection of the config, those not synced now included:
    /// their snoozes wait until they are.
    pub fn with_configured(mut self, ids: Vec<String>) -> Self {
        self.configured = ids;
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
        if self.connectors.is_empty() {
            warn!("no connectors configured, nothing to sync");
            return;
        }

        info!(
            "starting supervised sync for {} connector(s)",
            self.connectors.len()
        );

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
            move |id| idle.contains(id),
            cancel.clone(),
            || chrono::Utc::now().timestamp(),
        ));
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

        info!("all syncs stopped");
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
