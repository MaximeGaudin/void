//! Snooze wake-up, run by the sync daemon.
//!
//! Gmail has no public snooze API, so the state lives in the void store and
//! the daemon puts items back in the inbox itself. In remote store mode this
//! runs on the remote host, next to the connectors.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::connector::Connector;
use crate::db::{ChangeKind, Database, NewChange, WakeReason};
use crate::models::Snooze;
use crate::remote_changes::{self, Applied};

/// Longest the daemon sleeps between two passes. Snoozes created or
/// cancelled by another process (the CLI) are seen at the latest after this.
pub const WAKE_INTERVAL: Duration = Duration::from_secs(300);

/// After an in-process wake-up, wait this long so a burst of new messages
/// costs one pass.
const COALESCE: Duration = Duration::from_secs(1);

/// A due snooze whose remote unarchive keeps failing is retried with
/// exponential back-off from this delay...
const RETRY_INITIAL_SECS: i64 = 30;
/// ...up to this delay...
const RETRY_MAX_SECS: i64 = 3600;
/// ...and after this many failures it is brought back locally only.
const MAX_REMOTE_FAILURES: u32 = 8;

/// Woken by [`notify_snooze_activity`]: the daemon's wake loop re-checks
/// snoozes now instead of at its next deadline.
static ACTIVITY: Notify = Notify::const_new();

/// Tell the snooze wake loop that something may have ended a snooze: a
/// message was stored (it may interrupt a snoozed thread) or a snooze was
/// created or cancelled in this process.
pub fn notify_snooze_activity() {
    ACTIVITY.notify_one();
}

/// A snooze that ended during [`wake_snoozes`].
#[derive(Debug, Clone)]
pub struct WokenSnooze {
    pub snooze: Snooze,
    pub reason: WakeReason,
    /// Messages put back in the inbox locally.
    pub unarchived: usize,
}

/// Remote unarchive failures per snooze, for back-off between retries.
#[derive(Debug, Default)]
pub struct RetryState {
    failures: HashMap<String, (u32, i64)>,
}

impl RetryState {
    /// When the snooze `group_key` may be retried, if it failed before.
    fn not_before(&self, group_key: &str) -> Option<i64> {
        self.failures.get(group_key).map(|(_, at)| *at)
    }

    /// Record a failure at `now`; returns the failure count.
    fn failed(&mut self, group_key: &str, now: i64) -> u32 {
        let entry = self
            .failures
            .entry(group_key.to_string())
            .or_insert((0, now));
        entry.0 += 1;
        let delay = RETRY_INITIAL_SECS
            .saturating_mul(1i64 << (entry.0 - 1).min(16))
            .min(RETRY_MAX_SECS);
        entry.1 = now + delay;
        entry.0
    }

    fn clear(&mut self, group_key: &str) {
        self.failures.remove(group_key);
    }
}

/// End every snooze that is due or that new activity interrupted.
///
/// A due snooze is first moved back to the inbox on the service (Gmail: the
/// `INBOX` label). If that call fails the snooze stays active and is retried
/// on the next pass: unarchiving only locally would be undone by the next
/// Gmail inbox reconcile. For the same reason, the due snoozes of a connection
/// for which `idle` answers `true` (configured, but not synced now) wait until
/// it is synced again; without a connector, those of any other connection come
/// back locally. An interrupted snooze is already back in the inbox
/// on the service, so only the local state changes.
pub async fn wake_snoozes(
    db: &Database,
    connectors: &[Arc<dyn Connector>],
    now: i64,
) -> anyhow::Result<Vec<WokenSnooze>> {
    wake_snoozes_with_retry(db, connectors, &|_| false, now, &mut RetryState::default()).await
}

/// [`wake_snoozes`] with back-off for snoozes whose remote unarchive fails:
/// a failing snooze is skipped until its retry time, and after
/// `MAX_REMOTE_FAILURES` failures it is brought back locally anyway.
pub async fn wake_snoozes_with_retry(
    db: &Database,
    connectors: &[Arc<dyn Connector>],
    idle: &(dyn Fn(&str) -> bool + Send + Sync),
    now: i64,
    retry: &mut RetryState,
) -> anyhow::Result<Vec<WokenSnooze>> {
    let mut woken = Vec::new();
    let to_wake = db.snoozes_to_wake(now)?;
    // A snooze cancelled while its wake-up was failing is not coming back.
    retry
        .failures
        .retain(|key, _| to_wake.iter().any(|(s, _)| s.group_key == *key));
    for (snooze, reason) in to_wake {
        if reason == WakeReason::Due {
            if idle(&snooze.connection_id) {
                debug!(group_key = %snooze.group_key, "snooze due, waiting for its connection");
                continue;
            }
            if retry.not_before(&snooze.group_key).is_some_and(|t| t > now) {
                continue;
            }
            if let Some(conn) = connectors
                .iter()
                .find(|c| c.connection_id() == snooze.connection_id)
            {
                if let Err(e) = unarchive_remote(db, conn.as_ref(), &snooze, now).await {
                    let failures = retry.failed(&snooze.group_key, now);
                    if failures < MAX_REMOTE_FAILURES {
                        warn!(
                            group_key = %snooze.group_key,
                            connection_id = %snooze.connection_id,
                            error = %e,
                            failures,
                            "snooze wake-up: cannot move item back to the inbox, will retry"
                        );
                        continue;
                    }
                    error!(
                        group_key = %snooze.group_key,
                        connection_id = %snooze.connection_id,
                        error = %e,
                        "snooze wake-up: giving up on the service after {failures} failures, \
                         bringing the item back locally only"
                    );
                }
            }
        }
        retry.clear(&snooze.group_key);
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
    now: i64,
) -> anyhow::Result<()> {
    let Some(conv) = db.get_conversation(&snooze.conversation_id)? else {
        debug!(conversation_id = %snooze.conversation_id, "snooze: conversation gone, local wake only");
        return Ok(());
    };
    let msg_external_id = db
        .get_message_exact(&snooze.message_id)?
        .map(|m| m.external_id)
        .unwrap_or_default();
    if let Some(service) = conn.deferrable(&conv.external_id) {
        let change = NewChange {
            conversation_id: conv.id,
            connection_id: conv.connection_id,
            external_id: conv.external_id,
            kind: ChangeKind::Unarchive,
            data: None,
            archived_up_to: 0,
            from_inbox: false,
            reaction: None,
        };
        // What the service cannot take now is kept: the item comes back here
        // on time either way.
        let applied = remote_changes::request(db, service.as_ref(), &change, &|| now).await?;
        if let Applied::Refused(error) = applied {
            warn!(group_key = %snooze.group_key, error, "snooze wake-up: refused by the service");
        }
        return Ok(());
    }
    conn.unarchive(&msg_external_id, &conv.external_id).await
}

/// When the next pass is needed: the earliest due time (or retry time) of
/// an active snooze whose connection is synced, at most [`WAKE_INTERVAL`] from `now`.
fn next_deadline(
    db: &Database,
    idle: &(dyn Fn(&str) -> bool + Send + Sync),
    now: i64,
    retry: &RetryState,
) -> i64 {
    let fallback = now + WAKE_INTERVAL.as_secs() as i64;
    let earliest = db
        .list_active_snoozes()
        .unwrap_or_default()
        .iter()
        .filter(|s| !idle(&s.connection_id))
        .map(|s| {
            retry
                .not_before(&s.group_key)
                .map_or(s.snoozed_until, |t| t.max(s.snoozed_until))
        })
        .min();
    earliest.map_or(fallback, |t| t.clamp(now, fallback))
}

/// Wake snoozes when they are due, until `cancel` fires.
///
/// Sleeps until the earliest `snoozed_until` (bounded by [`WAKE_INTERVAL`])
/// instead of polling, and wakes early on [`notify_snooze_activity`]. `now`
/// is the wall clock in Unix seconds (injected for tests).
pub(crate) async fn run_wake_loop(
    db: Arc<Database>,
    connectors: Vec<Arc<dyn Connector>>,
    idle: impl Fn(&str) -> bool + Send + Sync,
    cancel: CancellationToken,
    now: impl Fn() -> i64,
) {
    let mut retry = RetryState::default();
    loop {
        let t = now();
        if let Err(e) = wake_snoozes_with_retry(&db, &connectors, &idle, t, &mut retry).await {
            warn!(error = %e, "snooze wake-up pass failed");
        }
        let t = now();
        let deadline = next_deadline(&db, &idle, t, &retry);
        // At least one second, so a due time in the past cannot spin.
        let sleep = Duration::from_secs((deadline - t).max(1) as u64);
        debug!(seconds = sleep.as_secs(), "next snooze check");
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(sleep) => {}
            _ = ACTIVITY.notified() => {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(COALESCE) => {}
                }
            }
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
    use crate::remote_changes::{ApplyChange, Refusal, RemoteChange};
    use crate::test_fixtures::{make_conversation, make_message};

    /// Records `unarchive` calls; fails them while `fail` is set.
    struct UnarchiveRecorder {
        calls: Mutex<Vec<(String, String)>>,
        fail: AtomicBool,
        /// The service can take changes later, but not now.
        defers: AtomicBool,
    }

    struct NotNow;

    #[async_trait]
    impl ApplyChange for NotNow {
        async fn apply(&self, _: &RemoteChange) -> Result<(), Refusal> {
            Err(Refusal::NotNow {
                error: "too many requests".into(),
                retry_in: Some(Duration::from_secs(600)),
            })
        }
    }

    impl UnarchiveRecorder {
        fn new(fail: bool) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                fail: AtomicBool::new(fail),
                defers: AtomicBool::new(false),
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
        fn deferrable(&self, _conv: &str) -> Option<Box<dyn ApplyChange>> {
            let defers = self.defers.load(Ordering::Relaxed);
            defers.then(|| Box::new(NotNow) as Box<dyn ApplyChange>)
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
    async fn a_service_that_defers_does_not_hold_the_wake_up() {
        let db = Database::open_in_memory().unwrap();
        seed(&db);
        let rec = UnarchiveRecorder::new(false);
        rec.defers.store(true, Ordering::Relaxed);
        let connectors: Vec<Arc<dyn Connector>> = vec![rec.clone()];

        let woken = wake_snoozes(&db, &connectors, 5_000).await.unwrap();
        assert_eq!(woken.len(), 1);
        assert!(!db.get_message("m1").unwrap().unwrap().is_archived);
        assert!(rec.calls.lock().unwrap().is_empty());
        let waiting = db.remote_changes("test-slack").unwrap();
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting[0].kind, ChangeKind::Unarchive);
        assert!(waiting[0].retry_at.unwrap() >= 5_600);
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
    async fn snooze_of_a_removed_connection_wakes_locally() {
        let db = Database::open_in_memory().unwrap();
        seed(&db);
        let woken = wake_snoozes(&db, &[], 5_000).await.unwrap();
        assert_eq!(woken.len(), 1);
        assert!(!db.get_message("m1").unwrap().unwrap().is_archived);
    }
}

#[cfg(test)]
mod loop_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::test_fixtures::{make_conversation, make_message};

    const T0: i64 = 1_000_000;

    /// Wall clock that follows tokio's paused clock from `T0`.
    fn clock() -> impl Fn() -> i64 + Send + 'static {
        let start = tokio::time::Instant::now();
        move || T0 + start.elapsed().as_secs() as i64
    }

    fn snooze(db: &Database, id: &str, ctx: &str, until: i64) {
        let mut msg = make_message(id, "c1", "test-slack", "hi", T0 - 100);
        msg.context_id = Some(ctx.into());
        db.upsert_message(&msg).unwrap();
        db.mark_message_archived_with_context(id).unwrap();
        db.snooze_message(&msg, T0 - 50, until).unwrap();
    }

    fn archived(db: &Database, id: &str) -> bool {
        db.get_message(id).unwrap().unwrap().is_archived
    }

    fn setup() -> Arc<Database> {
        let db = Arc::new(Database::open_in_memory().unwrap());
        db.upsert_conversation(&make_conversation("c1", "test-slack", "C1"))
            .unwrap();
        db
    }

    #[tokio::test(start_paused = true)]
    async fn wakes_at_the_due_time_not_at_a_poll_multiple() {
        let db = setup();
        snooze(&db, "m1", "t1", T0 + 601); // due in 10 min 1 s
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_wake_loop(
            Arc::clone(&db),
            Vec::new(),
            |_| false,
            cancel.clone(),
            clock(),
        ));

        tokio::time::sleep(Duration::from_secs(600)).await;
        assert!(archived(&db, "m1"), "not due yet");
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(!archived(&db, "m1"), "woken at 10 min, not at 10.5 min");
        cancel.cancel();
        task.await.unwrap();
    }

    /// Woken here only, a Gmail thread would be archived again by the first
    /// sync of the connection, with its snooze spent.
    #[tokio::test(start_paused = true)]
    async fn a_due_snooze_waits_for_a_connection_that_is_not_synced() {
        let db = setup();
        snooze(&db, "m1", "t1", T0 + 10);
        let idle = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_wake_loop(
            Arc::clone(&db),
            Vec::new(),
            {
                let idle = Arc::clone(&idle);
                move |id| id == "test-slack" && idle.load(Ordering::SeqCst)
            },
            cancel.clone(),
            clock(),
        ));
        tokio::time::sleep(Duration::from_secs(3600)).await;
        assert!(archived(&db, "m1"));
        assert_eq!(db.list_active_snoozes().unwrap().len(), 1);

        idle.store(false, Ordering::SeqCst);
        notify_snooze_activity();
        tokio::time::sleep(COALESCE + Duration::from_millis(10)).await;
        assert!(!archived(&db, "m1"));
        cancel.cancel();
        task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn activity_notification_rechecks_immediately() {
        let db = setup();
        snooze(&db, "m1", "t1", T0 + 3 * 3600);
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_wake_loop(
            Arc::clone(&db),
            Vec::new(),
            |_| false,
            cancel.clone(),
            clock(),
        ));
        tokio::time::sleep(Duration::from_secs(5)).await;

        // A reply lands in the snoozed thread, then the loop is poked.
        let mut reply = make_message("m2", "c1", "test-slack", "reply", T0 + 5);
        reply.context_id = Some("t1".into());
        db.upsert_message(&reply).unwrap();
        notify_snooze_activity();
        tokio::time::sleep(COALESCE + Duration::from_millis(10)).await;
        assert!(!archived(&db, "m1"), "interrupted snooze resurfaced");
        cancel.cancel();
        task.await.unwrap();
    }

    /// Fails every `unarchive` and counts the calls.
    struct AlwaysFails(AtomicUsize);

    #[async_trait::async_trait]
    impl Connector for AlwaysFails {
        fn connector_type(&self) -> crate::models::ConnectorType {
            crate::models::ConnectorType::from_static("slack")
        }
        fn connection_id(&self) -> &str {
            "test-slack"
        }
        async fn authenticate(&mut self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn start_sync(&self, _: Arc<Database>, _: CancellationToken) -> anyhow::Result<()> {
            Ok(())
        }
        async fn health_check(&self) -> anyhow::Result<crate::models::HealthStatus> {
            anyhow::bail!("not used")
        }
        async fn send_message(
            &self,
            _: &str,
            _: crate::models::MessageContent,
        ) -> anyhow::Result<String> {
            anyhow::bail!("not used")
        }
        async fn reply(
            &self,
            _: &str,
            _: crate::models::MessageContent,
            _: bool,
        ) -> anyhow::Result<String> {
            anyhow::bail!("not used")
        }
        async fn unarchive(&self, _: &str, _: &str) -> anyhow::Result<()> {
            self.0.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("thread deleted")
        }
    }

    #[tokio::test(start_paused = true)]
    async fn failing_unarchive_backs_off_then_resurfaces_locally() {
        let db = setup();
        snooze(&db, "m1", "t1", T0 + 10);
        let conn = Arc::new(AlwaysFails(AtomicUsize::new(0)));
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_wake_loop(
            Arc::clone(&db),
            vec![Arc::clone(&conn) as Arc<dyn Connector>],
            |_| false,
            cancel.clone(),
            clock(),
        ));

        // 30 s polling would make ~120 calls in an hour; back-off makes 6.
        tokio::time::sleep(Duration::from_secs(3600)).await;
        let calls = conn.0.load(Ordering::SeqCst);
        assert!(
            (5..=7).contains(&calls),
            "{calls} attempts in the first hour"
        );
        assert!(archived(&db, "m1"));

        // After MAX_REMOTE_FAILURES the item comes back locally.
        tokio::time::sleep(Duration::from_secs(4 * 3600)).await;
        assert_eq!(conn.0.load(Ordering::SeqCst), MAX_REMOTE_FAILURES as usize);
        assert!(!archived(&db, "m1"));
        cancel.cancel();
        task.await.unwrap();
    }
}
