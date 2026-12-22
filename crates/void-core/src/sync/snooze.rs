//! Snooze wake-up, run by the sync daemon.
//!
//! Gmail has no public snooze API, so the state lives in the void store and
//! the daemon puts items back in the inbox itself. In remote store mode this
//! runs on the remote host, next to the connectors.

use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::connector::Connector;
use crate::db::{Database, WakeReason};
use crate::models::Snooze;

/// How often the daemon looks for snoozes to end.
pub const WAKE_INTERVAL: Duration = Duration::from_secs(30);

/// A snooze that ended during [`wake_snoozes`].
#[derive(Debug, Clone)]
pub struct WokenSnooze {
    pub snooze: Snooze,
    pub reason: WakeReason,
    /// Messages put back in the inbox locally.
    pub unarchived: usize,
}

/// End every snooze that is due or that new activity interrupted.
///
/// A due snooze is first moved back to the inbox on the service (Gmail: the
/// `INBOX` label). If that call fails the snooze stays active and is retried
/// on the next pass: unarchiving only locally would be undone by the next
/// Gmail inbox reconcile. An interrupted snooze is already back in the inbox
/// on the service, so only the local state changes.
pub async fn wake_snoozes(
    db: &Database,
    connectors: &[Arc<dyn Connector>],
    now: i64,
) -> anyhow::Result<Vec<WokenSnooze>> {
    let mut woken = Vec::new();
    for (snooze, reason) in db.snoozes_to_wake(now)? {
        if reason == WakeReason::Due {
            if let Some(conn) = connectors
                .iter()
                .find(|c| c.connection_id() == snooze.connection_id)
            {
                if let Err(e) = unarchive_remote(db, conn.as_ref(), &snooze).await {
                    warn!(
                        group_key = %snooze.group_key,
                        connection_id = %snooze.connection_id,
                        error = %e,
                        "snooze wake-up: cannot move item back to the inbox, will retry"
                    );
                    continue;
                }
            }
        }
        let unarchived = db.resurface_snooze(&snooze, now)?;
        info!(
            group_key = %snooze.group_key,
            reason = reason.as_str(),
            unarchived,
            "snoozed item back in the inbox"
        );
        woken.push(WokenSnooze {
            snooze,
            reason,
            unarchived,
        });
    }
    Ok(woken)
}

async fn unarchive_remote(
    db: &Database,
    conn: &dyn Connector,
    snooze: &Snooze,
) -> anyhow::Result<()> {
    let Some(conv) = db.get_conversation(&snooze.conversation_id)? else {
        debug!(conversation_id = %snooze.conversation_id, "snooze: conversation gone, local wake only");
        return Ok(());
    };
    let msg_external_id = db
        .get_message(&snooze.message_id)?
        .map(|m| m.external_id)
        .unwrap_or_default();
    conn.unarchive(&msg_external_id, &conv.external_id).await
}

/// Run [`wake_snoozes`] every [`WAKE_INTERVAL`] until `cancel` fires.
pub(crate) async fn run_wake_loop(
    db: Arc<Database>,
    connectors: Vec<Arc<dyn Connector>>,
    cancel: CancellationToken,
) {
    loop {
        let now = chrono::Utc::now().timestamp();
        if let Err(e) = wake_snoozes(&db, &connectors, now).await {
            warn!(error = %e, "snooze wake-up pass failed");
        }
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(WAKE_INTERVAL) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    use async_trait::async_trait;

    use super::*;
    use crate::models::{ConnectorType, HealthStatus, Message, MessageContent};
    use crate::test_fixtures::{make_conversation, make_message};

    /// Records `unarchive` calls; fails them while `fail` is set.
    struct UnarchiveRecorder {
        calls: Mutex<Vec<(String, String)>>,
        fail: AtomicBool,
    }

    impl UnarchiveRecorder {
        fn new(fail: bool) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                fail: AtomicBool::new(fail),
            })
        }
    }

    #[async_trait]
    impl Connector for UnarchiveRecorder {
        fn connector_type(&self) -> ConnectorType {
            ConnectorType::from_static("slack")
        }
        fn connection_id(&self) -> &str {
            "test-slack"
        }
        async fn authenticate(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn start_sync(
            &self,
            _db: Arc<Database>,
            _cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn health_check(&self) -> anyhow::Result<HealthStatus> {
            anyhow::bail!("not used")
        }
        async fn send_message(&self, _to: &str, _c: MessageContent) -> anyhow::Result<String> {
            anyhow::bail!("not used")
        }
        async fn reply(
            &self,
            _id: &str,
            _c: MessageContent,
            _in_thread: bool,
        ) -> anyhow::Result<String> {
            anyhow::bail!("not used")
        }
        async fn unarchive(&self, external_id: &str, conv: &str) -> anyhow::Result<()> {
            self.calls
                .lock()
                .unwrap()
                .push((external_id.to_string(), conv.to_string()));
            if self.fail.load(Ordering::Relaxed) {
                anyhow::bail!("remote down");
            }
            Ok(())
        }
    }

    fn seed(db: &Database) -> Message {
        db.upsert_conversation(&make_conversation("c1", "test-slack", "C1"))
            .unwrap();
        let mut msg = make_message("m1", "c1", "test-slack", "hi", 1_000);
        msg.context_id = Some("t1".into());
        db.upsert_message(&msg).unwrap();
        db.mark_message_archived_with_context("m1").unwrap();
        db.snooze_message(&msg, 2_000, 5_000).unwrap();
        msg
    }

    #[tokio::test]
    async fn due_snooze_calls_remote_then_resurfaces() {
        let db = Database::open_in_memory().unwrap();
        seed(&db);
        let rec = UnarchiveRecorder::new(false);
        let connectors: Vec<Arc<dyn Connector>> = vec![rec.clone()];

        assert!(wake_snoozes(&db, &connectors, 4_999)
            .await
            .unwrap()
            .is_empty());
        let woken = wake_snoozes(&db, &connectors, 5_000).await.unwrap();

        assert_eq!(woken.len(), 1);
        assert_eq!(woken[0].reason, WakeReason::Due);
        assert_eq!(
            *rec.calls.lock().unwrap(),
            vec![("ext-m1".to_string(), "C1".to_string())]
        );
        assert!(!db.get_message("m1").unwrap().unwrap().is_archived);
    }

    #[tokio::test]
    async fn failed_remote_unarchive_keeps_snooze_for_retry() {
        let db = Database::open_in_memory().unwrap();
        let msg = seed(&db);
        let rec = UnarchiveRecorder::new(true);
        let connectors: Vec<Arc<dyn Connector>> = vec![rec.clone()];

        assert!(wake_snoozes(&db, &connectors, 6_000)
            .await
            .unwrap()
            .is_empty());
        assert!(db.get_message("m1").unwrap().unwrap().is_archived);
        assert!(db.snooze_for_message(&msg).unwrap().unwrap().is_active());

        rec.fail.store(false, Ordering::Relaxed);
        assert_eq!(
            wake_snoozes(&db, &connectors, 6_030).await.unwrap().len(),
            1
        );
        assert_eq!(rec.calls.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn interrupted_snooze_skips_remote_call() {
        let db = Database::open_in_memory().unwrap();
        seed(&db);
        let mut reply = make_message("m2", "c1", "test-slack", "reply", 3_000);
        reply.context_id = Some("t1".into());
        db.upsert_message(&reply).unwrap();
        let rec = UnarchiveRecorder::new(false);
        let connectors: Vec<Arc<dyn Connector>> = vec![rec.clone()];

        let woken = wake_snoozes(&db, &connectors, 3_000).await.unwrap();
        assert_eq!(woken.len(), 1);
        assert_eq!(woken[0].reason, WakeReason::Interrupted);
        assert!(rec.calls.lock().unwrap().is_empty());
        assert!(!db.get_message("m1").unwrap().unwrap().is_archived);
    }

    #[tokio::test]
    async fn snooze_without_running_connector_wakes_locally() {
        let db = Database::open_in_memory().unwrap();
        seed(&db);
        let woken = wake_snoozes(&db, &[], 5_000).await.unwrap();
        assert_eq!(woken.len(), 1);
        assert!(!db.get_message("m1").unwrap().unwrap().is_archived);
    }
}
