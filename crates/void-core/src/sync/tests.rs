use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::connector::Connector;
use crate::db::Database;
use crate::models::{ConnectorType, HealthStatus, MessageContent};

use super::lock::FileLock;
use super::SyncEngine;

/// Test-only connector that records calls and offers configurable behaviour
/// for `start_sync` (immediate error, block-until-cancelled, or both in turn).
enum SyncBehavior {
    /// Return `Err(..)` immediately.
    FailImmediately,
    /// Block until the cancellation token fires, then return `Ok(())`.
    BlockUntilCancelled,
    /// Fail on the first `n` calls, then block until cancelled.
    FailThenBlock(usize),
    /// Fail the first `n` health checks; sync until cancelled.
    UnhealthyFor(usize),
    /// A health check that never answers.
    NoAnswer,
}

struct MockConnector {
    connection_id: String,
    behavior: SyncBehavior,
    start_sync_calls: Arc<AtomicUsize>,
    /// Records the connection_ids that actually ran start_sync, in completion order.
    ran: Arc<StdMutex<Vec<String>>>,
    /// Set to true once start_sync observed the cancellation token.
    observed_cancel: Arc<std::sync::atomic::AtomicBool>,
    health_checks: AtomicUsize,
}

impl MockConnector {
    fn new(id: &str, behavior: SyncBehavior) -> Self {
        Self {
            connection_id: id.to_string(),
            behavior,
            start_sync_calls: Arc::new(AtomicUsize::new(0)),
            ran: Arc::new(StdMutex::new(Vec::new())),
            observed_cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            health_checks: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl Connector for MockConnector {
    fn connector_type(&self) -> ConnectorType {
        ConnectorType::from_static("slack")
    }

    fn connection_id(&self) -> &str {
        &self.connection_id
    }

    fn own_identity(&self) -> Option<crate::models::Identity> {
        Some(crate::models::Identity::new(["UME".to_string()]))
    }

    async fn authenticate(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn start_sync(
        &self,
        _db: Arc<Database>,
        cancel: CancellationToken,
    ) -> anyhow::Result<()> {
        self.start_sync_calls.fetch_add(1, Ordering::SeqCst);
        let call = self.start_sync_calls.load(Ordering::SeqCst);
        let result = match self.behavior {
            SyncBehavior::FailThenBlock(n) if call <= n => Err(anyhow::anyhow!("offline")),
            SyncBehavior::FailThenBlock(_)
            | SyncBehavior::UnhealthyFor(_)
            | SyncBehavior::NoAnswer => {
                cancel.cancelled().await;
                Ok(())
            }
            SyncBehavior::FailImmediately => Err(anyhow::anyhow!("boom")),
            SyncBehavior::BlockUntilCancelled => {
                cancel.cancelled().await;
                self.observed_cancel.store(true, Ordering::SeqCst);
                Ok(())
            }
        };
        self.ran.lock().unwrap().push(self.connection_id.clone());
        result
    }

    async fn health_check(&self) -> anyhow::Result<HealthStatus> {
        let checks = self.health_checks.fetch_add(1, Ordering::SeqCst) + 1;
        if matches!(self.behavior, SyncBehavior::UnhealthyFor(n) if checks <= n) {
            anyhow::bail!("no network");
        }
        if matches!(self.behavior, SyncBehavior::NoAnswer) {
            std::future::pending::<()>().await;
        }
        Ok(HealthStatus {
            connection_id: self.connection_id.clone(),
            connector_type: ConnectorType::from_static("slack"),
            ok: true,
            message: "ok".into(),
            last_sync: None,
            message_count: None,
            warning: None,
        })
    }

    async fn send_message(&self, _to: &str, _content: MessageContent) -> anyhow::Result<String> {
        Ok("ok".into())
    }

    async fn reply(
        &self,
        _message_id: &str,
        _content: MessageContent,
        _in_thread: bool,
    ) -> anyhow::Result<String> {
        Ok("ok".into())
    }
}

fn temp_store_dir(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("void-sync-{label}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test(start_paused = true)]
async fn run_calls_start_sync_on_every_connector() {
    let dir = temp_store_dir("multi");
    let db = Arc::new(Database::open_in_memory().unwrap());

    let a = Arc::new(MockConnector::new("a", SyncBehavior::BlockUntilCancelled));
    let b = Arc::new(MockConnector::new("b", SyncBehavior::BlockUntilCancelled));
    let a_calls = Arc::clone(&a.start_sync_calls);
    let b_calls = Arc::clone(&b.start_sync_calls);

    let lock = FileLock::acquire(&dir.join("LOCK")).unwrap();
    let engine = SyncEngine::new(
        vec![a as Arc<dyn Connector>, b as Arc<dyn Connector>],
        Arc::clone(&db),
        &dir,
    );

    let cancel = CancellationToken::new();
    let run = tokio::spawn({
        let cancel = cancel.clone();
        async move { engine.run_supervised(cancel, &lock).await }
    });
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(a_calls.load(Ordering::SeqCst), 1, "connector a synced once");
    assert_eq!(b_calls.load(Ordering::SeqCst), 1, "connector b synced once");
    let me = db.identity("a").unwrap().expect("recorded before the sync");
    assert_eq!(me.ids, ["UME"]);

    cancel.cancel();
    run.await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(start_paused = true)]
async fn run_continues_when_one_connector_errors() {
    let dir = temp_store_dir("broken");
    let db = Arc::new(Database::open_in_memory().unwrap());

    let bad = Arc::new(MockConnector::new("bad", SyncBehavior::FailImmediately));
    let good = Arc::new(MockConnector::new(
        "good",
        SyncBehavior::BlockUntilCancelled,
    ));
    let bad_calls = Arc::clone(&bad.start_sync_calls);
    let good_calls = Arc::clone(&good.start_sync_calls);
    let good_ran = Arc::clone(&good.ran);

    let lock = FileLock::acquire(&dir.join("LOCK")).unwrap();
    let engine = SyncEngine::new(
        vec![bad as Arc<dyn Connector>, good as Arc<dyn Connector>],
        db,
        &dir,
    );

    // The failing connector is retried on its own; its sibling keeps running.
    let cancel = CancellationToken::new();
    let run = tokio::spawn({
        let cancel = cancel.clone();
        async move { engine.run_supervised(cancel, &lock).await }
    });
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert!(
        bad_calls.load(Ordering::SeqCst) >= 2,
        "failing connector retried"
    );
    assert_eq!(
        good_calls.load(Ordering::SeqCst),
        1,
        "sibling not restarted"
    );

    cancel.cancel();
    run.await.unwrap();
    assert_eq!(good_ran.lock().unwrap().as_slice(), ["good"]);
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn cancellation_stops_the_connectors() {
    let dir = temp_store_dir("cancel");
    let db = Arc::new(Database::open_in_memory().unwrap());

    let conn = Arc::new(MockConnector::new(
        "blocker",
        SyncBehavior::BlockUntilCancelled,
    ));
    let observed = Arc::clone(&conn.observed_cancel);

    let lock = FileLock::acquire(&dir.join("LOCK")).unwrap();
    let engine = SyncEngine::new(vec![conn as Arc<dyn Connector>], db, &dir);

    let cancel = CancellationToken::new();
    let cancel_for_task = cancel.clone();
    let handle = tokio::spawn(async move { engine.run_supervised(cancel_for_task, &lock).await });

    // Give the spawned sync loop a moment to start blocking.
    tokio::time::sleep(Duration::from_millis(50)).await;

    cancel.cancel();
    // run() should now drain the blocked connector and finish.
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("run() did not finish after cancellation")
        .expect("join");

    assert!(
        observed.load(Ordering::SeqCst),
        "connector observed the cancellation token"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn run_with_no_connectors_waits_for_the_stop() {
    let dir = temp_store_dir("empty");
    let db = Arc::new(Database::open_in_memory().unwrap());

    let lock = FileLock::acquire(&dir.join("LOCK")).unwrap();
    let engine = SyncEngine::new(vec![], db, &dir);
    let cancel = CancellationToken::new();
    let run = engine.run_supervised(cancel.clone(), &lock);
    tokio::pin!(run);
    let early = tokio::time::timeout(Duration::from_millis(50), &mut run).await;
    assert!(early.is_err(), "snoozes still have to end");
    cancel.cancel();
    run.await;

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn file_lock_acquire_and_release() {
    let dir = std::env::temp_dir().join(format!("void-lock-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let lock_path = dir.join("LOCK");

    {
        let _lock = FileLock::acquire(&lock_path).unwrap();
        assert!(lock_path.exists());

        let result = FileLock::acquire(&lock_path);
        assert!(result.is_err());
    }

    assert!(!lock_path.exists());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn file_lock_stale_lock_auto_removed() {
    let dir = std::env::temp_dir().join(format!("void-lock-stale-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let lock_path = dir.join("LOCK");

    // Write a lock with a PID that definitely doesn't exist
    std::fs::write(&lock_path, "pid=999999999").unwrap();
    assert!(lock_path.exists());

    // Should auto-remove the stale lock and acquire successfully
    let _lock = FileLock::acquire(&lock_path).unwrap();
    assert!(lock_path.exists());

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn file_lock_malformed_lock_file_overwritten() {
    let dir = std::env::temp_dir().join(format!("void-lock-garbage-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let lock_path = dir.join("LOCK");

    std::fs::write(&lock_path, "not-a-pid-line\n").unwrap();

    let _lock = FileLock::acquire(&lock_path).unwrap();
    // Read through `daemon_pid`: a held lock is unreadable on Windows.
    assert_eq!(super::daemon_pid(&dir), Some(std::process::id()));

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn daemon_running_while_the_lock_is_held() {
    let dir = std::env::temp_dir().join(format!("void-daemon-detect-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    assert!(!super::daemon_running(&dir));
    {
        let _lock = FileLock::acquire(&dir.join("LOCK")).unwrap();
        assert!(super::is_daemon_running(&dir));
        assert_eq!(super::daemon_pid(&dir), Some(std::process::id()));
    }
    assert!(!super::daemon_running(&dir));
    assert_eq!(super::daemon_pid(&dir), None);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn leftover_lock_file_with_our_pid_is_not_a_running_daemon() {
    // A crashed daemon leaves the file; nobody holds the lock.
    let dir = std::env::temp_dir().join(format!("void-daemon-leftover-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("LOCK"), format!("pid={}", std::process::id())).unwrap();
    assert!(!super::daemon_running(&dir));
    assert_eq!(super::daemon_pid(&dir), None);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn concurrent_acquire_gives_the_lock_to_exactly_one() {
    let dir = std::env::temp_dir().join(format!("void-lock-race-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("LOCK");
    let barrier = Arc::new(std::sync::Barrier::new(4));
    // Threads whose acquire call has returned. A winner keeps its lock until
    // every other thread has given up, so a loser retrying late on a slow
    // machine cannot win after the release and be counted twice.
    let finished = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let barrier = Arc::clone(&barrier);
            let finished = Arc::clone(&finished);
            let path = path.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let result = FileLock::acquire(&path);
                finished.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                result.map(|lock| {
                    let deadline = std::time::Instant::now() + Duration::from_secs(30);
                    while finished.load(std::sync::atomic::Ordering::SeqCst) < 4
                        && std::time::Instant::now() < deadline
                    {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    drop(lock);
                })
            })
        })
        .collect();
    let won = handles
        .into_iter()
        .map(|h| h.join().unwrap())
        .filter(Result::is_ok)
        .count();
    assert_eq!(won, 1);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn parse_lock_pid_accepts_both_formats() {
    assert_eq!(super::parse_lock_pid("pid=42\n"), Some(42));
    assert_eq!(super::parse_lock_pid(" 42 "), Some(42));
    assert_eq!(super::parse_lock_pid(""), None);
    assert_eq!(super::parse_lock_pid("pid=abc"), None);
}

/// Environment variable telling [`lock_holder_child`] which lock to hold.
const LOCK_CHILD_ENV: &str = "VOID_TEST_LOCK_CHILD_PATH";

/// Not a test: run as a child process by
/// `lock_is_released_when_the_owner_is_killed`.
#[test]
#[ignore = "helper process for lock_is_released_when_the_owner_is_killed"]
fn lock_holder_child() {
    let Ok(path) = std::env::var(LOCK_CHILD_ENV) else {
        return;
    };
    let _lock = FileLock::acquire(std::path::Path::new(&path)).unwrap();
    std::thread::sleep(Duration::from_secs(60));
}

#[cfg(unix)]
#[test]
fn lock_is_released_when_the_owner_is_killed() {
    let dir = std::env::temp_dir().join(format!("void-lock-kill-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("LOCK");
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "sync::tests::lock_holder_child",
            "--ignored",
            "--nocapture",
        ])
        .env(LOCK_CHILD_ENV, &path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !super::daemon_running(&dir) {
        assert!(
            std::time::Instant::now() < deadline,
            "child never took the lock"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(super::daemon_pid(&dir), Some(child.id()));
    assert!(FileLock::acquire(&path).is_err(), "held by the child");

    child.kill().unwrap(); // SIGKILL: no Drop, the file stays behind
    child.wait().unwrap();
    assert!(path.exists());
    assert!(!super::daemon_running(&dir));
    let _lock = FileLock::acquire(&path).expect("kernel released the lock");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn is_daemon_running_false_when_pid_is_stale() {
    let dir = std::env::temp_dir().join(format!("void-daemon-stale-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let lock_path = dir.join("LOCK");
    std::fs::write(&lock_path, "pid=999999999").unwrap();
    assert!(!super::is_daemon_running(&dir));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn file_lock_ignores_lock_owned_by_a_non_void_process() {
    let dir = std::env::temp_dir().join(format!("void-lock-recycled-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let lock_path = dir.join("LOCK");

    // PID 1 is alive on every supported platform but is never the void
    // daemon: a recycled PID must not look like a running sync instance.
    std::fs::write(&lock_path, "pid=1").unwrap();

    let _lock = FileLock::acquire(&lock_path).expect("recycled PID must be treated as stale");
    // Read through `daemon_pid`: a held lock is unreadable on Windows.
    assert_eq!(super::daemon_pid(&dir), Some(std::process::id()));

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn is_daemon_running_false_when_pid_is_not_a_void_process() {
    let dir = std::env::temp_dir().join(format!("void-daemon-recycled-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("LOCK"), "pid=1").unwrap();
    assert!(!super::is_daemon_running(&dir));
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test(start_paused = true)]
async fn supervised_connector_is_never_given_up_and_reports_its_state() {
    let dir = temp_store_dir("never-give-up");
    let db = Arc::new(Database::open_in_memory().unwrap());
    let conn = Arc::new(MockConnector::new("flaky", SyncBehavior::FailThenBlock(11)));
    let calls = Arc::clone(&conn.start_sync_calls);
    let lock = FileLock::acquire(&dir.join("LOCK")).unwrap();
    let engine = SyncEngine::new(vec![conn as Arc<dyn Connector>], Arc::clone(&db), &dir);

    let cancel = CancellationToken::new();
    let run = tokio::spawn({
        let cancel = cancel.clone();
        async move { engine.run_supervised(cancel, &lock).await }
    });
    let status = || {
        db.get_sync_state("flaky", super::engine::SUPERVISOR_STATUS_KEY)
            .unwrap()
            .unwrap_or_default()
    };

    tokio::time::sleep(Duration::from_secs(100)).await;
    assert!(status().starts_with("failing since"), "{}", status());
    assert!(status().contains("offline"), "{}", status());

    // 11 failures take at most ~2 000 s of back-off; the old supervisor gave
    // up after the 10th.
    tokio::time::sleep(Duration::from_secs(2_400)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 12, "12th attempt is running");
    assert!(status().starts_with("running since"), "{}", status());

    cancel.cancel();
    run.await.unwrap();
    assert!(status().starts_with("stopped at"), "{}", status());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn daemon_pid_falls_back_to_the_sidecar_when_lock_is_unreadable() {
    // Windows locks are mandatory, so `LOCK` cannot be read while held:
    // the PID must still be found through `LOCK.pid`.
    let dir = std::env::temp_dir().join(format!("void-lock-sidecar-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    {
        let _lock = FileLock::acquire(&dir.join("LOCK")).unwrap();
        assert!(dir.join("LOCK.pid").exists());
        // Simulate an unreadable/garbled LOCK on this platform.
        std::fs::write(dir.join("LOCK"), "").unwrap();
        assert_eq!(super::daemon_pid(&dir), Some(std::process::id()));
    }
    assert!(!dir.join("LOCK.pid").exists(), "sidecar removed on release");
    std::fs::remove_dir_all(&dir).ok();
}

/// Dropped after one failed check, a connection stayed out of the sync until
/// the next edit of config.toml.
#[tokio::test(start_paused = true)]
async fn an_unhealthy_connector_syncs_once_its_check_passes() {
    let dir = temp_store_dir("unhealthy");
    let db = Arc::new(Database::open_in_memory().unwrap());
    let conn = Arc::new(MockConnector::new("late", SyncBehavior::UnhealthyFor(2)));
    let calls = Arc::clone(&conn.start_sync_calls);
    let lock = FileLock::acquire(&dir.join("LOCK")).unwrap();
    let engine = SyncEngine::new(vec![conn as Arc<dyn Connector>], Arc::clone(&db), &dir)
        .with_unhealthy(["late".to_string()].into());

    let cancel = CancellationToken::new();
    let run = tokio::spawn({
        let cancel = cancel.clone();
        async move { engine.run_supervised(cancel, &lock).await }
    });
    let status = || {
        db.get_sync_state("late", super::SUPERVISOR_STATUS_KEY)
            .unwrap()
            .unwrap_or_default()
    };
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(status().starts_with("failing since"), "{}", status());
    assert!(status().contains("no network"), "{}", status());
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    tokio::time::sleep(Duration::from_secs(90)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(status().starts_with("running since"), "{}", status());
    cancel.cancel();
    run.await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

/// Ctrl+C, or a change of config.toml, waited ten seconds for the check.
#[tokio::test(start_paused = true)]
async fn a_health_check_without_answer_does_not_delay_the_stop() {
    let dir = temp_store_dir("no-answer");
    let db = Arc::new(Database::open_in_memory().unwrap());
    let conn = Arc::new(MockConnector::new("mute", SyncBehavior::NoAnswer));
    let lock = FileLock::acquire(&dir.join("LOCK")).unwrap();
    let engine = SyncEngine::new(vec![conn as Arc<dyn Connector>], db, &dir)
        .with_unhealthy(["mute".to_string()].into());

    let cancel = CancellationToken::new();
    let run = tokio::spawn({
        let cancel = cancel.clone();
        async move { engine.run_supervised(cancel, &lock).await }
    });
    tokio::time::sleep(Duration::from_secs(5)).await;
    cancel.cancel();
    let stopped = tokio::time::timeout(Duration::from_secs(1), run).await;
    stopped.expect("the engine stops at once").unwrap();
    std::fs::remove_dir_all(&dir).ok();
}
