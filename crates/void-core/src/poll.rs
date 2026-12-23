//! One polling loop for every poll-based connector.
//!
//! Seven connectors (Hacker News, Google News, Reddit, GitHub, Circleback,
//! Withings, LinkedIn) each carried their own copy of the same loop, and the
//! copies drifted: some clamp the interval and some panic on `0`, none can be
//! cancelled while a poll is in flight, errors are only logged, and nothing
//! records when the last poll worked. [`run_polling`] owns all of that once:
//!
//! - the interval is validated ([`clamp_interval`]: never below
//!   [`MIN_POLL_INTERVAL`], so `0` cannot panic `tokio::time::interval`);
//! - the poll future itself is raced against the [`CancellationToken`], so a
//!   stalled HTTP call never blocks shutdown;
//! - consecutive failures back off exponentially (capped), and a
//!   [`fatal`] error ends the loop so the supervisor sees it;
//! - [`PollHealth`] records the last success, the last error and the failure
//!   count, for `health_check` and `void doctor`; with [`PollSpec::persist_in`]
//!   the same record is written to `sync_state` under [`POLL_STATUS_KEY`] so
//!   other processes (`void sync --status`) can read it ([`load_poll_status`]);
//! - a poll may ask for a different delay before the next one
//!   ([`PollOutcome::NextIn`], e.g. GitHub's `X-Poll-Interval`);
//! - waits are measured on both the monotonic and the wall clock, so a poll
//!   due while the machine was asleep runs right after it wakes.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};

use crate::db::Database;

/// `sync_state` key (per connection) holding the JSON of the connection's
/// last [`PollStatus`], written after every poll by loops whose spec has
/// [`PollSpec::persist_in`]. Shape:
/// `{"last_success": RFC 3339 | null, "last_error_at": RFC 3339 | null,
///   "last_error": string | null, "consecutive_failures": n}`.
pub const POLL_STATUS_KEY: &str = "poll_status";

/// Smallest accepted poll interval. Shorter configured values are raised to it.
pub const MIN_POLL_INTERVAL: Duration = Duration::from_secs(10);

/// Default cap of the error backoff (the delay never goes below the interval).
pub const DEFAULT_MAX_ERROR_BACKOFF: Duration = Duration::from_secs(30 * 60);

/// Extra time beyond the interval after which a poll counts as a catch-up
/// (the daemon was stopped, the machine slept, or polls kept failing).
pub const CATCH_UP_GRACE: Duration = Duration::from_secs(180);

/// Longest single sleep, so the wall-clock deadline is re-checked after a suspend.
const MAX_SLEEP_SLICE: Duration = Duration::from_secs(60);

/// Raise `interval` to [`MIN_POLL_INTERVAL`] if it is shorter (including `0`).
pub fn clamp_interval(interval: Duration) -> Duration {
    interval.max(MIN_POLL_INTERVAL)
}

/// Where a loop persists its [`PollStatus`].
#[derive(Clone)]
pub struct PollStatusStore {
    db: Arc<Database>,
    connection_id: String,
}

impl std::fmt::Debug for PollStatusStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PollStatusStore")
            .field("connection_id", &self.connection_id)
            .finish_non_exhaustive()
    }
}

impl PollStatusStore {
    fn save(&self, status: &PollStatus) {
        let mut status = status.clone();
        if status.last_success.is_none() {
            // None since this process started: tell the one before.
            status.last_success =
                load_poll_status(&self.db, &self.connection_id).and_then(|s| s.last_success);
        }
        let written = serde_json::to_string(&status)
            .map_err(|e| e.to_string())
            .and_then(|json| {
                self.db
                    .set_sync_state(&self.connection_id, POLL_STATUS_KEY, &json)
                    .map_err(|e| e.to_string())
            });
        if let Err(e) = written {
            warn!(connection_id = %self.connection_id, "could not save poll status: {e}");
        }
    }
}

/// The [`PollStatus`] a polling loop last persisted for `connection_id`
/// (see [`POLL_STATUS_KEY`]), `None` if it never did or the row is unreadable.
pub fn load_poll_status(db: &Database, connection_id: &str) -> Option<PollStatus> {
    let json = db.get_sync_state(connection_id, POLL_STATUS_KEY).ok()??;
    serde_json::from_str(&json).ok()
}

/// Static description of one polling loop.
#[derive(Debug, Clone)]
pub struct PollSpec {
    /// Name used in log lines, e.g. `"hackernews:hn"`.
    pub label: String,
    /// Delay between two successful polls; clamped with [`clamp_interval`].
    pub interval: Duration,
    /// Run the first poll immediately (`true`) or after one interval.
    pub poll_immediately: bool,
    /// Upper bound of the error backoff. The effective cap is
    /// `max(interval, max_error_backoff)`.
    pub max_error_backoff: Duration,
    /// Persist the loop's health after every poll ([`PollSpec::persist_in`]).
    pub status_store: Option<PollStatusStore>,
}

impl PollSpec {
    /// A spec with the defaults: first poll immediately, backoff capped at
    /// [`DEFAULT_MAX_ERROR_BACKOFF`].
    pub fn new(label: impl Into<String>, interval: Duration) -> Self {
        Self {
            label: label.into(),
            interval,
            poll_immediately: true,
            max_error_backoff: DEFAULT_MAX_ERROR_BACKOFF,
            status_store: None,
        }
    }

    /// Write the loop's [`PollStatus`] to `sync_state` (`connection_id`,
    /// [`POLL_STATUS_KEY`]) after every poll, so other processes can read it.
    pub fn persist_in(mut self, db: Arc<Database>, connection_id: impl Into<String>) -> Self {
        self.status_store = Some(PollStatusStore {
            db,
            connection_id: connection_id.into(),
        });
        self
    }

    /// Delay after `failures` consecutive failed polls (`failures >= 1`):
    /// `interval * 2^(failures-1)`, capped by `max(interval, max_error_backoff)`.
    pub fn error_delay(&self, failures: u32) -> Duration {
        let interval = clamp_interval(self.interval);
        let cap = interval.max(self.max_error_backoff);
        interval
            .saturating_mul(2u32.saturating_pow(failures.saturating_sub(1).min(30)))
            .min(cap)
    }
}

/// What a successful poll asks the loop to do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PollOutcome {
    /// Wait the configured interval.
    #[default]
    Continue,
    /// Wait this long instead (a server-provided interval). Clamped with
    /// [`clamp_interval`].
    NextIn(Duration),
}

/// Context handed to each poll.
#[derive(Debug, Clone)]
pub struct PollContext {
    /// `true` for the first poll and whenever the last success is older than
    /// `interval + CATCH_UP_GRACE` (wall clock): show progress, widen windows.
    pub catching_up: bool,
    /// Time of the previous successful poll, if any.
    pub last_success: Option<DateTime<Utc>>,
    /// The loop's token; pass it to [`crate::http::send_with_retry`].
    pub cancel: CancellationToken,
}

/// A snapshot of a loop's health.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PollStatus {
    /// End of the last successful poll.
    pub last_success: Option<DateTime<Utc>>,
    /// End of the last failed poll.
    pub last_error_at: Option<DateTime<Utc>>,
    /// Message of the last failed poll (kept after a later success).
    pub last_error: Option<String>,
    /// Failures since the last success.
    pub consecutive_failures: u32,
}

/// Shared, cloneable health record of a polling loop.
///
/// The connector keeps a clone and reads [`PollHealth::status`] from its
/// `health_check`; the loop writes it.
#[derive(Debug, Clone, Default)]
pub struct PollHealth(Arc<Mutex<PollStatus>>);

impl PollHealth {
    /// A fresh record: no success, no error.
    pub fn new() -> Self {
        Self::default()
    }

    /// Current snapshot.
    pub fn status(&self) -> PollStatus {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn record_success(&self, at: DateTime<Utc>) {
        let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
        s.last_success = Some(at);
        s.consecutive_failures = 0;
    }

    fn record_failure(&self, at: DateTime<Utc>, message: String) -> u32 {
        let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
        s.last_error_at = Some(at);
        s.last_error = Some(message);
        s.consecutive_failures = s.consecutive_failures.saturating_add(1);
        s.consecutive_failures
    }
}

/// Marker for an error that retrying cannot fix (revoked credential, …).
#[derive(Debug, thiserror::Error)]
#[error("{0:#}")]
pub struct FatalPollError(pub anyhow::Error);

/// Wrap `err` so [`run_polling`] stops and returns it instead of backing off.
pub fn fatal(err: impl Into<anyhow::Error>) -> anyhow::Error {
    FatalPollError(err.into()).into()
}

/// Run `poll` every `spec.interval` until `cancel` fires.
///
/// Returns `Ok(())` on cancellation, and `Err` only when a poll returns an
/// error built with [`fatal`]. Ordinary errors are recorded in `health`,
/// logged, and retried after [`PollSpec::error_delay`].
pub async fn run_polling<F, Fut>(
    spec: PollSpec,
    cancel: CancellationToken,
    health: PollHealth,
    mut poll: F,
) -> anyhow::Result<()>
where
    F: FnMut(PollContext) -> Fut,
    Fut: Future<Output = anyhow::Result<PollOutcome>>,
{
    let interval = clamp_interval(spec.interval);
    if interval != spec.interval {
        warn!(
            label = %spec.label,
            configured_secs = spec.interval.as_secs(),
            used_secs = interval.as_secs(),
            "poll interval below the minimum, using the minimum"
        );
    }
    let catch_up_after =
        chrono::Duration::from_std(interval + CATCH_UP_GRACE).unwrap_or(chrono::Duration::MAX);

    if !spec.poll_immediately && !sleep_until_due(interval, &cancel).await {
        return Ok(());
    }

    loop {
        let last_success = health.status().last_success;
        let ctx = PollContext {
            catching_up: last_success.is_none_or(|t| Utc::now() - t > catch_up_after),
            last_success,
            cancel: cancel.clone(),
        };

        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                debug!(label = %spec.label, "poll cancelled in flight");
                return Ok(());
            }
            r = poll(ctx) => r,
        };

        let next = match result {
            Ok(PollOutcome::Continue) => {
                health.record_success(Utc::now());
                interval
            }
            Ok(PollOutcome::NextIn(d)) => {
                health.record_success(Utc::now());
                clamp_interval(d)
            }
            Err(e) if e.is::<FatalPollError>() => {
                health.record_failure(Utc::now(), format!("{e:#}"));
                if let Some(store) = &spec.status_store {
                    store.save(&health.status());
                }
                error!(label = %spec.label, "poll failed permanently: {e:#}");
                return Err(e);
            }
            Err(e) => {
                let failures = health.record_failure(Utc::now(), format!("{e:#}"));
                let delay = spec.error_delay(failures);
                warn!(
                    label = %spec.label,
                    failures,
                    retry_in_secs = delay.as_secs(),
                    "poll failed: {e:#}"
                );
                delay
            }
        };
        if let Some(store) = &spec.status_store {
            store.save(&health.status());
        }

        if !sleep_until_due(next, &cancel).await {
            return Ok(());
        }
    }
}

/// A `health_check` answer built from a loop's [`PollHealth`]: `ok` unless the
/// last poll failed, `last_sync` = the last successful poll. `ok_message` is
/// used while healthy.
pub fn health_status(
    connection_id: &str,
    connector_type: crate::models::ConnectorType,
    health: &PollHealth,
    ok_message: &str,
) -> crate::models::HealthStatus {
    let status = health.status();
    let (ok, message) = match (&status.last_error, status.consecutive_failures) {
        (Some(err), n) if n > 0 => (false, format!("last poll failed ({n} in a row): {err}")),
        _ => (true, ok_message.to_string()),
    };
    crate::models::HealthStatus::new(connection_id, connector_type, ok, message)
        .with_last_sync(status.last_success.map(|t| t.timestamp()))
}

/// Sleep `delay`, or less if the wall clock says it has elapsed (the machine
/// slept). Returns `false` when cancelled.
async fn sleep_until_due(delay: Duration, cancel: &CancellationToken) -> bool {
    let mono_deadline = tokio::time::Instant::now() + delay;
    let wall_deadline =
        Utc::now() + chrono::Duration::from_std(delay).unwrap_or(chrono::Duration::MAX);
    loop {
        let mono_left = mono_deadline.saturating_duration_since(tokio::time::Instant::now());
        let wall_left = (wall_deadline - Utc::now())
            .to_std()
            .unwrap_or(Duration::ZERO);
        let left = mono_left.min(wall_left);
        if left.is_zero() {
            return true;
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return false,
            _ = tokio::time::sleep(left.min(MAX_SLEEP_SLICE)) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn spec(secs: u64) -> PollSpec {
        PollSpec::new("test", Duration::from_secs(secs))
    }

    #[test]
    fn health_status_reports_the_last_failure_and_success() {
        let health = PollHealth::new();
        let ty = crate::models::ConnectorType::from_static("x");
        let fresh = health_status("c", ty, &health, "fine");
        assert!(fresh.ok);
        assert_eq!(fresh.message, "fine");
        assert!(fresh.last_sync.is_none());

        health.record_success(Utc::now());
        health.record_failure(Utc::now(), "boom".into());
        let failing = health_status("c", ty, &health, "fine");
        assert!(!failing.ok);
        assert!(failing.message.contains("boom"), "{}", failing.message);
        assert!(failing.last_sync.is_some());

        health.record_success(Utc::now());
        assert!(health_status("c", ty, &health, "fine").ok);
    }

    #[test]
    fn a_restart_does_not_forget_the_last_success() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let store = PollStatusStore {
            db: Arc::clone(&db),
            connection_id: "gh".into(),
        };
        let at = DateTime::from_timestamp(1_700_000_000, 0);
        store.save(&PollStatus {
            last_success: at,
            ..Default::default()
        });
        // A new process whose first poll fails.
        let health = PollHealth::new();
        health.record_failure(Utc::now(), "offline".into());
        store.save(&health.status());
        let stored = load_poll_status(&db, "gh").unwrap();
        assert_eq!((stored.last_success, stored.consecutive_failures), (at, 1));
    }

    #[test]
    fn zero_and_tiny_intervals_are_clamped() {
        assert_eq!(clamp_interval(Duration::ZERO), MIN_POLL_INTERVAL);
        assert_eq!(clamp_interval(Duration::from_secs(1)), MIN_POLL_INTERVAL);
        assert_eq!(
            clamp_interval(Duration::from_secs(3600)),
            Duration::from_secs(3600)
        );
    }

    #[test]
    fn error_delay_grows_and_is_capped() {
        let s = spec(30);
        assert_eq!(s.error_delay(1), Duration::from_secs(30));
        assert_eq!(s.error_delay(2), Duration::from_secs(60));
        assert_eq!(s.error_delay(3), Duration::from_secs(120));
        assert_eq!(s.error_delay(100), DEFAULT_MAX_ERROR_BACKOFF);
        // A long interval is never shortened by the cap.
        assert_eq!(spec(3600).error_delay(5), Duration::from_secs(3600));
    }

    #[tokio::test(start_paused = true)]
    async fn polls_on_the_interval_and_records_success() {
        let cancel = CancellationToken::new();
        let health = PollHealth::new();
        let calls = Arc::new(AtomicU32::new(0));
        let c = calls.clone();
        let task = tokio::spawn(run_polling(
            spec(60),
            cancel.clone(),
            health.clone(),
            move |_| {
                c.fetch_add(1, Ordering::SeqCst);
                async { Ok(PollOutcome::Continue) }
            },
        ));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1, "first poll is immediate");
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        tokio::time::sleep(Duration::from_secs(120)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        assert!(health.status().last_success.is_some());
        cancel.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn zero_interval_does_not_panic() {
        let cancel = CancellationToken::new();
        let calls = Arc::new(AtomicU32::new(0));
        let c = calls.clone();
        let task = tokio::spawn(run_polling(
            spec(0),
            cancel.clone(),
            PollHealth::new(),
            move |_| {
                c.fetch_add(1, Ordering::SeqCst);
                async { Ok(PollOutcome::Continue) }
            },
        ));
        tokio::time::sleep(MIN_POLL_INTERVAL * 3 + Duration::from_secs(1)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        cancel.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_interrupts_an_in_flight_poll() {
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_polling(
            spec(60),
            cancel.clone(),
            PollHealth::new(),
            |_| async {
                // A poll stuck on a half-open connection.
                std::future::pending::<()>().await;
                Ok(PollOutcome::Continue)
            },
        ));
        tokio::time::sleep(Duration::from_secs(5)).await;
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("loop ends promptly")
            .unwrap()
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn errors_back_off_and_are_recorded() {
        let cancel = CancellationToken::new();
        let health = PollHealth::new();
        let calls = Arc::new(AtomicU32::new(0));
        let c = calls.clone();
        let task = tokio::spawn(run_polling(
            spec(60),
            cancel.clone(),
            health.clone(),
            move |_| {
                c.fetch_add(1, Ordering::SeqCst);
                async { Err(anyhow::anyhow!("boom")) }
            },
        ));
        // Polls at t=0, 60 (1st delay 60), 180 (2nd delay 120), 420 (240).
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2, "second delay is doubled");
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        let status = health.status();
        assert_eq!(status.consecutive_failures, 3);
        assert_eq!(status.last_error.as_deref(), Some("boom"));
        assert!(status.last_success.is_none());
        cancel.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn success_resets_the_failure_count() {
        let cancel = CancellationToken::new();
        let health = PollHealth::new();
        let calls = Arc::new(AtomicU32::new(0));
        let c = calls.clone();
        let task = tokio::spawn(run_polling(
            spec(60),
            cancel.clone(),
            health.clone(),
            move |_| {
                let n = c.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n == 0 {
                        Err(anyhow::anyhow!("transient"))
                    } else {
                        Ok(PollOutcome::Continue)
                    }
                }
            },
        ));
        tokio::time::sleep(Duration::from_secs(61)).await;
        let status = health.status();
        assert_eq!(status.consecutive_failures, 0);
        assert!(status.last_success.is_some());
        assert_eq!(status.last_error.as_deref(), Some("transient"));
        cancel.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn fatal_error_ends_the_loop() {
        let health = PollHealth::new();
        let err = run_polling(
            spec(60),
            CancellationToken::new(),
            health.clone(),
            |_| async { Err(fatal(anyhow::anyhow!("token revoked"))) },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("token revoked"));
        assert_eq!(health.status().consecutive_failures, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn server_interval_overrides_the_next_wait() {
        let cancel = CancellationToken::new();
        let calls = Arc::new(AtomicU32::new(0));
        let c = calls.clone();
        let task = tokio::spawn(run_polling(
            spec(60),
            cancel.clone(),
            PollHealth::new(),
            move |_| {
                c.fetch_add(1, Ordering::SeqCst);
                async { Ok(PollOutcome::NextIn(Duration::from_secs(300))) }
            },
        ));
        tokio::time::sleep(Duration::from_secs(250)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        cancel.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn first_poll_is_a_catch_up_and_can_be_delayed() {
        let cancel = CancellationToken::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        let mut spec = spec(60);
        spec.poll_immediately = false;
        let task = tokio::spawn(run_polling(
            spec,
            cancel.clone(),
            PollHealth::new(),
            move |ctx| {
                s.lock().unwrap().push(ctx.catching_up);
                async { Ok(PollOutcome::Continue) }
            },
        ));
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert!(
            seen.lock().unwrap().is_empty(),
            "first poll waits one interval"
        );
        tokio::time::sleep(Duration::from_secs(95)).await;
        // Paused tokio time does not move the wall clock, so the second poll
        // sees a recent success.
        assert_eq!(*seen.lock().unwrap(), vec![true, false]);
        cancel.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn persisted_status_is_readable_from_sync_state() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        assert!(load_poll_status(&db, "gh").is_none());
        let cancel = CancellationToken::new();
        let calls = Arc::new(AtomicU32::new(0));
        let c = calls.clone();
        let task = tokio::spawn(run_polling(
            spec(60).persist_in(Arc::clone(&db), "gh"),
            cancel.clone(),
            PollHealth::new(),
            move |_| {
                let n = c.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n == 0 {
                        Ok(PollOutcome::Continue)
                    } else {
                        Err(anyhow::anyhow!("HTTP 401: bad credentials"))
                    }
                }
            },
        ));
        tokio::time::sleep(Duration::from_secs(1)).await;
        let ok = load_poll_status(&db, "gh").expect("written after a success");
        assert!(ok.last_success.is_some());
        assert_eq!(ok.consecutive_failures, 0);

        tokio::time::sleep(Duration::from_secs(60)).await;
        let failed = load_poll_status(&db, "gh").expect("written after a failure");
        assert_eq!(failed.consecutive_failures, 1);
        assert_eq!(
            failed.last_error.as_deref(),
            Some("HTTP 401: bad credentials")
        );
        assert!(failed.last_error_at.is_some());
        assert_eq!(failed.last_success, ok.last_success);
        let raw = db.get_sync_state("gh", POLL_STATUS_KEY).unwrap().unwrap();
        assert!(raw.contains("\"consecutive_failures\":1"), "{raw}");
        cancel.cancel();
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn fatal_error_is_persisted() {
        let db = Arc::new(Database::open_in_memory().unwrap());
        run_polling(
            spec(60).persist_in(Arc::clone(&db), "wi"),
            CancellationToken::new(),
            PollHealth::new(),
            |_| async { Err(fatal(anyhow::anyhow!("token revoked"))) },
        )
        .await
        .unwrap_err();
        let status = load_poll_status(&db, "wi").unwrap();
        assert_eq!(status.last_error.as_deref(), Some("token revoked"));
    }
}
