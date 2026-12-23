//! Keep a long-running task alive: restart it with exponential backoff
//! whenever it fails, panics or stops on its own, until cancelled.
//!
//! Used for every connector by [`SyncEngine`](super::SyncEngine) and for the
//! WhatsApp RPC endpoint by the CLI daemon.

use std::future::Future;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use super::shutdown::{run_with_grace, RunningTask};

/// How long a task may take to end once cancelled; then it is aborted, so
/// that one stuck connector delays neither the stop of the daemon nor a
/// change of configuration.
pub const STOP_LIMIT: Duration = Duration::from_secs(10);

/// Restart policy of [`supervise`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backoff {
    /// Delay before the first restart; doubles on each consecutive failure.
    pub initial: Duration,
    /// Longest delay between two attempts. The supervisor never gives up:
    /// once this is reached it keeps retrying at this pace.
    pub max: Duration,
    /// An attempt that ran at least this long resets the failure count.
    pub stable_after: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            initial: Duration::from_secs(5),
            max: Duration::from_secs(300),
            stable_after: Duration::from_secs(60),
        }
    }
}

impl Backoff {
    /// Delay before restart number `failures` (1-based), without jitter.
    pub fn delay(&self, failures: u32) -> Duration {
        let factor = 2u32.saturating_pow(failures.saturating_sub(1).min(16));
        self.initial.saturating_mul(factor).min(self.max)
    }
}

/// What happened to the supervised task, reported to the caller's callback
/// (for logs and status rows).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SuperviseEvent {
    /// Attempt number `attempt` (1-based) is starting. `failures` is the
    /// count of consecutive failures before it.
    Started { attempt: u32, failures: u32 },
    /// The current attempt has been running for `stable_after`: the failure
    /// count is reset.
    Stable,
    /// The attempt failed (error, panic, or ended without being cancelled);
    /// the next one starts after `retry_in`.
    Failed {
        failures: u32,
        error: String,
        retry_in: Duration,
    },
    /// Cancelled: the supervisor returned.
    Stopped,
}

/// Run `task` until `cancel` fires, restarting it after every failure.
///
/// Each attempt runs in its own tokio task, so a panic is caught, logged and
/// treated as a failure. An attempt that returns `Ok(())` while `cancel` is
/// not cancelled is also a failure: a sync loop is not supposed to end on its
/// own. Consecutive failures back off per `backoff` (with up to 10 % jitter);
/// the supervisor never gives up.
///
/// Once cancelled, an attempt still running after [`STOP_LIMIT`] is aborted.
pub async fn supervise<F, Fut>(
    name: &str,
    cancel: CancellationToken,
    backoff: Backoff,
    mut task: F,
    mut on_event: impl FnMut(&SuperviseEvent),
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
{
    let _running = RunningTask::new(name);
    let mut failures = 0u32;
    let mut attempt = 0u32;
    loop {
        if cancel.is_cancelled() {
            break;
        }
        attempt += 1;
        on_event(&SuperviseEvent::Started { attempt, failures });
        info!(task = name, attempt, "starting");
        let mut handle = tokio::spawn(task());
        let joined = run_with_grace(&cancel, STOP_LIMIT, async {
            tokio::select! {
                joined = &mut handle => joined,
                _ = tokio::time::sleep(backoff.stable_after) => {
                    failures = 0;
                    on_event(&SuperviseEvent::Stable);
                    (&mut handle).await
                }
            }
        })
        .await;
        let Some(joined) = joined else {
            warn!(
                task = name,
                "still running {STOP_LIMIT:?} after it was told to stop, aborting it"
            );
            handle.abort();
            // Let it drop what it holds, unless it is in a blocking call.
            let _ = tokio::time::timeout(Duration::from_secs(1), handle).await;
            break;
        };
        let error = match joined {
            _ if cancel.is_cancelled() => break,
            Ok(Ok(())) => "stopped on its own".to_string(),
            Ok(Err(e)) => format!("{e:#}"),
            Err(join) if join.is_panic() => format!("panicked: {}", panic_message(join)),
            Err(join) => format!("task aborted: {join}"),
        };

        failures += 1;
        let retry_in = with_jitter(backoff.delay(failures));
        if failures == 1 {
            warn!(task = name, "{error} — restarting in {retry_in:?}");
        } else {
            error!(
                task = name,
                failures, "{error} — failed {failures} times in a row, restarting in {retry_in:?}"
            );
        }
        on_event(&SuperviseEvent::Failed {
            failures,
            error,
            retry_in,
        });

        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(retry_in) => {}
        }
    }
    on_event(&SuperviseEvent::Stopped);
}

fn panic_message(join: tokio::task::JoinError) -> String {
    let payload = join.into_panic();
    payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".into())
}

/// Add up to 10 % to `delay` so restarts of several tasks do not align.
fn with_jitter(delay: Duration) -> Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let tenth = delay / 10;
    let extra = tenth.mul_f64(f64::from(nanos % 1000) / 1000.0);
    delay + extra
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;

    #[test]
    fn delay_grows_then_caps() {
        let b = Backoff::default();
        let secs: Vec<u64> = (1..=10).map(|n| b.delay(n).as_secs()).collect();
        assert_eq!(secs, [5, 10, 20, 40, 80, 160, 300, 300, 300, 300]);
        assert_eq!(b.delay(u32::MAX), b.max);
    }

    fn events() -> (Arc<Mutex<Vec<SuperviseEvent>>>, impl FnMut(&SuperviseEvent)) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&log);
        (log, move |e: &SuperviseEvent| {
            sink.lock().unwrap().push(e.clone())
        })
    }

    /// A task that fails `fail_times` times, then blocks until cancelled.
    fn flaky(
        calls: &Arc<AtomicU32>,
        fail_times: u32,
        cancel: &CancellationToken,
        how: fn(u32) -> anyhow::Result<()>,
    ) -> impl FnMut() -> std::pin::Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> {
        let calls = Arc::clone(calls);
        let cancel = cancel.clone();
        move || {
            let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
            let cancel = cancel.clone();
            Box::pin(async move {
                if n <= fail_times {
                    return how(n);
                }
                cancel.cancelled().await;
                Ok(())
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn keeps_retrying_past_ten_failures() {
        let cancel = CancellationToken::new();
        let calls = Arc::new(AtomicU32::new(0));
        let (log, sink) = events();
        let handle = tokio::spawn({
            let cancel = cancel.clone();
            let task = flaky(&calls, 12, &cancel, |n| anyhow::bail!("offline {n}"));
            async move { supervise("t", cancel, Backoff::default(), task, sink).await }
        });

        // 12 failures need well under 12 × 330 s of back-off.
        tokio::time::sleep(Duration::from_secs(12 * 330)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 13, "13th attempt is running");
        cancel.cancel();
        handle.await.unwrap();
        let log = log.lock().unwrap();
        assert_eq!(log.last(), Some(&SuperviseEvent::Stopped));
        let failures = log
            .iter()
            .filter(|e| matches!(e, SuperviseEvent::Failed { .. }))
            .count();
        assert_eq!(failures, 12);
    }

    #[tokio::test(start_paused = true)]
    async fn a_panic_is_caught_and_restarted() {
        let cancel = CancellationToken::new();
        let calls = Arc::new(AtomicU32::new(0));
        let (log, sink) = events();
        let handle = tokio::spawn({
            let cancel = cancel.clone();
            let task = flaky(&calls, 1, &cancel, |_| panic!("index out of bounds"));
            async move { supervise("t", cancel, Backoff::default(), task, sink).await }
        });

        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        cancel.cancel();
        handle.await.unwrap();
        let log = log.lock().unwrap();
        assert!(log.iter().any(|e| matches!(e,
            SuperviseEvent::Failed { error, .. } if error.contains("panicked: index out of bounds"))));
    }

    #[tokio::test(start_paused = true)]
    async fn ending_without_cancel_is_restarted() {
        let cancel = CancellationToken::new();
        let calls = Arc::new(AtomicU32::new(0));
        let (_log, sink) = events();
        let handle = tokio::spawn({
            let cancel = cancel.clone();
            let task = flaky(&calls, 2, &cancel, |_| Ok(()));
            async move { supervise("t", cancel, Backoff::default(), task, sink).await }
        });

        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        cancel.cancel();
        handle.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_stable_run_resets_the_backoff() {
        let cancel = CancellationToken::new();
        let calls = Arc::new(AtomicU32::new(0));
        let (log, sink) = events();
        let task = {
            let calls = Arc::clone(&calls);
            move || {
                let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                async move {
                    // Attempts 1-3 fail fast; attempt 4 runs 2 min, then fails.
                    if n == 4 {
                        tokio::time::sleep(Duration::from_secs(120)).await;
                    }
                    anyhow::bail!("fail {n}")
                }
            }
        };
        let handle = tokio::spawn({
            let cancel = cancel.clone();
            async move { supervise("t", cancel, Backoff::default(), task, sink).await }
        });
        tokio::time::sleep(Duration::from_secs(159)).await;
        cancel.cancel();
        handle.await.unwrap();
        let failures: Vec<u32> = log
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                SuperviseEvent::Failed { failures, .. } => Some(*failures),
                _ => None,
            })
            .collect();
        assert_eq!(failures, [1, 2, 3, 1]);
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_during_backoff_returns_promptly() {
        let cancel = CancellationToken::new();
        let (log, sink) = events();
        let handle = tokio::spawn({
            let cancel = cancel.clone();
            async move {
                supervise(
                    "t",
                    cancel,
                    Backoff::default(),
                    || async { anyhow::bail!("down") },
                    sink,
                )
                .await
            }
        });
        tokio::time::sleep(Duration::from_secs(1)).await;
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("supervisor stops during back-off")
            .unwrap();
        assert_eq!(log.lock().unwrap().last(), Some(&SuperviseEvent::Stopped));
    }

    /// #185: a task that ignores the cancellation is listed while it is
    /// waited for, then aborted.
    #[tokio::test(start_paused = true)]
    async fn a_task_that_does_not_stop_is_named_then_aborted() {
        let cancel = CancellationToken::new();
        let held = Arc::new(());
        let handle = tokio::spawn({
            let (cancel, held) = (cancel.clone(), Arc::clone(&held));
            async move {
                let task = || {
                    let held = Arc::clone(&held);
                    async move {
                        std::future::pending::<()>().await;
                        drop(held);
                        Ok(())
                    }
                };
                supervise("stuck-task", cancel, Backoff::default(), task, |_| {}).await
            }
        });
        let listed = || super::super::running_tasks().contains(&"stuck-task".to_string());
        // Past `stable_after`, where the attempt is awaited on another path.
        tokio::time::sleep(Duration::from_secs(90)).await;
        cancel.cancel();
        tokio::time::sleep(STOP_LIMIT - Duration::from_secs(1)).await;
        assert!(listed());
        tokio::time::timeout(Duration::from_secs(3), handle)
            .await
            .expect("the supervisor returns")
            .unwrap();
        assert!(!listed());
        assert_eq!(Arc::strong_count(&held), 1, "the task was dropped");
    }
}
