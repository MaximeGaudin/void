//! Stopping the sync daemon: turn SIGINT/SIGTERM into a cancellation, name
//! what is slow to stop, and never outlive [`FORCE_EXIT_AFTER`].

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::Mutex;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

/// How long after the signal the tasks still running are logged.
const REPORT_AFTER: Duration = Duration::from_secs(5);

/// How long after the signal the process exits by itself, whatever still
/// runs. Below the 20 s after which `void sync stop` and launchd send
/// SIGKILL, and above what an orderly stop can take: 11 s for the
/// connectors ([`STOP_LIMIT`](super::supervise::STOP_LIMIT)), 5 s for hooks.
pub const FORCE_EXIT_AFTER: Duration = Duration::from_secs(17);

/// How long a connector told to stop may finish what it is storing.
pub const IN_FLIGHT_GRACE: Duration = Duration::from_secs(3);

static RUNNING: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Lists a task in [`running_tasks`] until it is dropped.
pub struct RunningTask(String);

impl RunningTask {
    pub fn new(name: impl Into<String>) -> Self {
        let name = name.into();
        running().push(name.clone());
        Self(name)
    }
}

impl Drop for RunningTask {
    fn drop(&mut self) {
        let mut running = running();
        if let Some(i) = running.iter().position(|n| *n == self.0) {
            running.remove(i);
        }
    }
}

fn running() -> std::sync::MutexGuard<'static, Vec<String>> {
    RUNNING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Names of the tasks a stop has to wait for (connectors, RPC, hooks).
pub fn running_tasks() -> Vec<String> {
    running().clone()
}

/// Run `task`; once `cancel` fires it has `grace` left to end by itself.
/// `None` when it did not: it is dropped.
pub async fn run_with_grace<F: std::future::Future>(
    cancel: &CancellationToken,
    grace: Duration,
    task: F,
) -> Option<F::Output> {
    tokio::select! {
        biased;
        output = task => Some(output),
        () = async {
            cancel.cancelled().await;
            tokio::time::sleep(grace).await;
        } => None,
    }
}

/// Cancels a token on SIGINT or SIGTERM. Keep it for as long as the process
/// can be asked to stop: once tokio listened to a signal, the signal does
/// nothing by itself any more, so without a listener it would be lost.
pub struct ShutdownHandler {
    task: tokio::task::JoinHandle<()>,
    /// Its drop tells the watchdog that everything stopped.
    _done: Sender<()>,
}

impl ShutdownHandler {
    pub fn install(cancel: CancellationToken) -> Self {
        let (done, stopped) = std::sync::mpsc::channel();
        let task = tokio::spawn(async move {
            let signal = wait_for_shutdown_signal().await;
            eprintln!("\nShutting down gracefully... (press Ctrl+C again to force quit)");
            info!(signal, "received shutdown signal, shutting down...");
            cancel.cancel();
            // A thread: tokio's timers stop when its workers are blocked.
            std::thread::spawn(move || {
                watch(&stopped, REPORT_AFTER, FORCE_EXIT_AFTER, || {
                    std::process::exit(1)
                });
            });
            if tokio::signal::ctrl_c().await.is_ok() {
                eprintln!("\nForce exiting.");
                std::process::exit(1);
            }
        });
        Self { task, _done: done }
    }
}

impl Drop for ShutdownHandler {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Log what still runs after `report_after`, and call `force_exit` after
/// `limit`, unless `stopped` is closed before.
fn watch(
    stopped: &Receiver<()>,
    report_after: Duration,
    limit: Duration,
    force_exit: impl FnOnce(),
) {
    let timed_out = |wait| stopped.recv_timeout(wait) == Err(RecvTimeoutError::Timeout);
    if !timed_out(report_after) {
        return;
    }
    let tasks = running_tasks().join(", ");
    warn!(%tasks, "still stopping after {report_after:?}");
    if !timed_out(limit.saturating_sub(report_after)) {
        return;
    }
    let tasks = running_tasks().join(", ");
    error!(%tasks, "not stopped after {limit:?}, force exiting");
    force_exit();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_watchdog_exits_only_when_something_is_stuck() {
        let ms = Duration::from_millis;
        let mut exited = false;
        let (done, stopped) = std::sync::mpsc::channel();
        watch(&stopped, ms(1), ms(20), || exited = true);
        assert!(exited, "nothing reported the end of the shutdown");

        let mut exited = false;
        drop(done);
        watch(&stopped, ms(1), ms(20), || exited = true);
        assert!(!exited);
    }

    #[tokio::test(start_paused = true)]
    async fn grace_starts_when_cancelled() {
        let cancel = CancellationToken::new();
        let grace = Duration::from_secs(2);
        let long = tokio::time::sleep(Duration::from_secs(60));
        assert!(run_with_grace(&cancel, grace, long).await.is_some());

        cancel.cancel();
        let short = tokio::time::sleep(Duration::from_secs(1));
        assert!(run_with_grace(&cancel, grace, short).await.is_some());
        let stuck = std::future::pending::<()>();
        assert!(run_with_grace(&cancel, grace, stuck).await.is_none());
    }
}
