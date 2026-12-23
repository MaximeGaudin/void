mod daemon;
mod engine;
mod lock;
mod scheduled;
mod shutdown;
mod snooze;
mod supervise;

#[cfg(test)]
mod tests;

pub use daemon::is_daemon_running;
pub use engine::{SyncEngine, SUPERVISOR_STATUS_KEY};
pub use lock::{daemon_pid, daemon_running, lock_held, parse_lock_pid, FileLock, LOCK_FILE};
pub use scheduled::{caught_up, daemon_owner, missed_something};
pub use shutdown::{
    run_with_grace, running_tasks, RunningTask, ShutdownHandler, FORCE_EXIT_AFTER, IN_FLIGHT_GRACE,
};
pub use snooze::{
    notify_snooze_activity, wake_snoozes, wake_snoozes_with_retry, RetryState, WokenSnooze,
    WAKE_INTERVAL,
};
pub use supervise::{supervise, Backoff, SuperviseEvent, STOP_LIMIT};
