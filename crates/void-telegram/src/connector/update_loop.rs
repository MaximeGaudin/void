//! The live update loop, written against a small [`UpdateSource`] trait so
//! its error handling can be tested without a Telegram connection.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use grammers_mtsender::InvocationError;
use tokio_util::sync::CancellationToken;
use tracing::warn;
use void_core::sync::{run_with_grace, IN_FLIGHT_GRACE};

/// Where updates come from: the grammers update stream in production, a
/// scripted fake in tests.
pub(crate) trait UpdateSource {
    type Update;

    fn next_update(&mut self)
        -> impl Future<Output = Result<Self::Update, InvocationError>> + Send;

    /// Persist the update state (pts/qts/seq...) so a restart resumes here.
    fn persist_state(&mut self) -> impl Future<Output = ()> + Send;

    /// Whether it is a message sent a while ago, which arrives only now.
    fn is_late(update: &Self::Update) -> bool;
}

/// A message older than this was missed, not live.
const LATE_SECS: i64 = 30;

fn is_late_at(sent: i64, now: i64) -> bool {
    now - sent > LATE_SECS
}

impl UpdateSource for grammers_client::client::UpdateStream {
    type Update = grammers_client::update::Update;

    fn next_update(
        &mut self,
    ) -> impl Future<Output = Result<Self::Update, InvocationError>> + Send {
        self.next()
    }

    async fn persist_state(&mut self) {
        if let Err(e) = self.sync_update_state().await {
            warn!(error = %e, "failed to persist telegram update state");
        }
    }

    fn is_late(update: &Self::Update) -> bool {
        use grammers_client::update::Update;
        let now = chrono::Utc::now().timestamp();
        matches!(update, Update::NewMessage(m) if is_late_at(m.date().as_second(), now))
    }
}

/// How often the update state is written while updates keep arriving.
pub(crate) const STATE_FLUSH_INTERVAL: Duration = Duration::from_secs(10);

/// Extra attempts to store an update before giving up on the stream.
const HANDLE_RETRIES: u32 = 3;

/// How a stream error is handled.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StreamError {
    /// Retrying cannot help: the session was revoked or the connection
    /// runner is gone. The loop returns `Err` so the sync engine restarts
    /// the connector with backoff and reports the cause.
    Fatal,
    /// Network trouble and the like: retry after a backoff.
    Transient,
}

pub(crate) fn classify(err: &InvocationError) -> StreamError {
    match err {
        InvocationError::Rpc(rpc) if rpc.code == 401 => StreamError::Fatal,
        InvocationError::Dropped(_) => StreamError::Fatal,
        _ => StreamError::Transient,
    }
}

/// Backoff between failed `next()` calls.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Backoff {
    pub base: Duration,
    pub max: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            base: Duration::from_secs(1),
            max: Duration::from_secs(60),
        }
    }
}

impl Backoff {
    /// Delay after the `failures`-th consecutive failure (1-based).
    pub(crate) fn delay(&self, failures: u32) -> Duration {
        let factor = 1u32 << failures.saturating_sub(1).min(16);
        self.base.saturating_mul(factor).min(self.max)
    }
}

/// Read updates until cancelled, handing each one to `handle`.
///
/// Stream errors are classified: fatal ones end the loop with `Err`,
/// transient ones are retried after an exponential, cancel-aware backoff.
/// The update state is not persisted after an error. An update that cannot
/// be stored is retried; if it still fails the loop returns `Err` without
/// persisting the state, so the update is replayed after the restart.
pub(crate) async fn run_update_loop<S, H, Fut>(
    source: &mut S,
    mut handle: H,
    cancel: &CancellationToken,
    backoff: Backoff,
    flush_every: Duration,
) -> anyhow::Result<()>
where
    S: UpdateSource,
    H: FnMut(Arc<S::Update>) -> Fut,
    Fut: Future<Output = anyhow::Result<()>>,
{
    let mut failures = 0u32;
    // The state is written at most once per `flush_every` (it rewrites and
    // fsyncs the whole session file), and on the way out.
    let mut dirty = false;
    let mut flush_at = tokio::time::Instant::now() + flush_every;
    loop {
        let next = tokio::select! {
            _ = cancel.cancelled() => {
                if dirty {
                    source.persist_state().await;
                }
                return Ok(());
            }
            _ = tokio::time::sleep_until(flush_at), if dirty => {
                source.persist_state().await;
                dirty = false;
                continue;
            }
            next = source.next_update() => next,
        };
        match next {
            Ok(update) => {
                failures = 0;
                let update = Arc::new(update);
                let mut attempt = 0u32;
                loop {
                    // Not persisted when interrupted: replayed at the next start.
                    let handled = run_with_grace(cancel, IN_FLIGHT_GRACE, handle(update.clone()));
                    let Some(handled) = handled.await else {
                        return Ok(());
                    };
                    match handled {
                        Ok(()) => break,
                        Err(e) if attempt < HANDLE_RETRIES => {
                            attempt += 1;
                            let delay = backoff.delay(attempt);
                            warn!(error = %e, attempt, "error storing telegram update, retrying");
                            tokio::select! {
                                _ = cancel.cancelled() => return Ok(()),
                                _ = tokio::time::sleep(delay) => {}
                            }
                        }
                        Err(e) => {
                            // Do not persist the update state: after a restart
                            // Telegram replays this update from the last saved
                            // state instead of skipping it for good.
                            return Err(anyhow::anyhow!(
                                "failed to store a telegram update after {} attempts: {e}",
                                HANDLE_RETRIES + 1
                            ));
                        }
                    }
                }
                if !dirty {
                    dirty = true;
                    flush_at = tokio::time::Instant::now() + flush_every;
                }
            }
            Err(e) => match classify(&e) {
                StreamError::Fatal => {
                    // Updates handled so far were stored: keep their state.
                    if dirty {
                        source.persist_state().await;
                    }
                    return Err(anyhow::anyhow!(
                        "telegram update stream stopped: {e}. If the session was terminated \
                         from another device, run `void setup` to log in again."
                    ));
                }
                StreamError::Transient => {
                    failures += 1;
                    let delay = backoff.delay(failures);
                    warn!(error = %e, failures, delay_ms = delay.as_millis() as u64, "telegram update stream error, backing off");
                    tokio::select! {
                        _ = cancel.cancelled() => return Ok(()),
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
            },
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::VecDeque;

    use grammers_mtsender::RpcError;

    use super::*;

    /// Scripted source: yields the queued results, then waits forever.
    pub(crate) struct FakeSource {
        pub queue: VecDeque<Result<u32, InvocationError>>,
        pub next_calls: usize,
        pub persisted: usize,
    }

    impl FakeSource {
        pub(crate) fn new(items: Vec<Result<u32, InvocationError>>) -> Self {
            Self {
                queue: items.into(),
                next_calls: 0,
                persisted: 0,
            }
        }
    }

    impl UpdateSource for FakeSource {
        type Update = u32;

        fn next_update(&mut self) -> impl Future<Output = Result<u32, InvocationError>> + Send {
            self.next_calls += 1;
            let item = self.queue.pop_front();
            async move {
                match item {
                    Some(r) => r,
                    None => std::future::pending().await,
                }
            }
        }

        /// Odd ones are.
        fn is_late(update: &u32) -> bool {
            update % 2 == 1
        }

        fn persist_state(&mut self) -> impl Future<Output = ()> + Send {
            self.persisted += 1;
            async {}
        }
    }

    pub(crate) fn rpc(code: i32, name: &str) -> InvocationError {
        InvocationError::Rpc(RpcError {
            code,
            name: name.into(),
            value: None,
            caused_by: None,
        })
    }

    fn fast() -> Backoff {
        Backoff {
            base: Duration::from_millis(1),
            max: Duration::from_millis(4),
        }
    }

    #[test]
    fn classify_revoked_session_and_dead_runner_as_fatal() {
        assert_eq!(
            classify(&rpc(401, "AUTH_KEY_UNREGISTERED")),
            StreamError::Fatal
        );
        assert_eq!(
            classify(&InvocationError::Dropped("updates channel was closed")),
            StreamError::Fatal
        );
        assert_eq!(classify(&rpc(500, "INTERNAL")), StreamError::Transient);
        assert_eq!(
            classify(&InvocationError::Io(std::io::Error::other("reset"))),
            StreamError::Transient
        );
    }

    #[test]
    fn backoff_grows_and_is_capped() {
        let b = Backoff::default();
        assert_eq!(b.delay(1), Duration::from_secs(1));
        assert_eq!(b.delay(2), Duration::from_secs(2));
        assert_eq!(b.delay(4), Duration::from_secs(8));
        assert_eq!(b.delay(30), Duration::from_secs(60));
    }

    /// TG-03: a revoked session ends the loop with an error instead of
    /// spinning; the state is not persisted after the error.
    #[tokio::test]
    async fn revoked_session_ends_the_loop() {
        let mut src = FakeSource::new(vec![Ok(1), Err(rpc(401, "SESSION_REVOKED"))]);
        let mut seen = Vec::new();
        let cancel = CancellationToken::new();
        let result = run_update_loop(
            &mut src,
            |u: Arc<u32>| {
                seen.push(*u);
                async { Ok(()) }
            },
            &cancel,
            fast(),
            Duration::from_secs(3600),
        )
        .await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("void setup"), "{err}");
        assert_eq!(seen, vec![1]);
        assert_eq!(src.next_calls, 2);
        assert_eq!(src.persisted, 1);
    }

    /// TG-06: a burst of updates writes the session state once per flush
    /// interval, plus a final flush on shutdown, not once per update.
    #[tokio::test]
    async fn state_writes_are_debounced() {
        let mut src = FakeSource::new((0..50).map(Ok).collect());
        let cancel = CancellationToken::new();
        let mut handled = 0;
        let run = run_update_loop(
            &mut src,
            |_: Arc<u32>| {
                handled += 1;
                async { Ok(()) }
            },
            &cancel,
            fast(),
            Duration::from_millis(50),
        );
        let stopper = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            cancel.cancel();
        };
        let (result, ()) = tokio::join!(run, stopper);
        result.unwrap();
        assert_eq!(handled, 50);
        // one timed flush after the burst; nothing dirty left on cancel
        assert_eq!(src.persisted, 1);
    }

    /// TG-05: a storage failure is retried before the state is persisted.
    #[tokio::test]
    async fn failed_store_is_retried_before_state_is_saved() {
        let mut src = FakeSource::new(vec![Ok(1)]);
        let cancel = CancellationToken::new();
        let mut calls = 0;
        let run = run_update_loop(
            &mut src,
            |_: Arc<u32>| {
                calls += 1;
                let fail = calls == 1;
                async move {
                    if fail {
                        anyhow::bail!("database is locked")
                    }
                    Ok(())
                }
            },
            &cancel,
            fast(),
            Duration::from_secs(3600),
        );
        let stopper = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            cancel.cancel();
        };
        let (result, ()) = tokio::join!(run, stopper);
        result.unwrap();
        assert_eq!(calls, 2);
        // once, on cancel (debounced)
        assert_eq!(src.persisted, 1);
    }

    /// TG-05: an update that can never be stored ends the loop without
    /// persisting the state that would skip it.
    #[tokio::test]
    async fn unstorable_update_is_not_skipped() {
        let mut src = FakeSource::new(vec![Ok(1)]);
        let cancel = CancellationToken::new();
        let result = run_update_loop(
            &mut src,
            |_: Arc<u32>| async { anyhow::bail!("disk full") },
            &cancel,
            fast(),
            Duration::from_secs(3600),
        )
        .await;
        assert!(result.unwrap_err().to_string().contains("disk full"));
        assert_eq!(src.persisted, 0);
    }

    /// TG-03: a closed update channel (runner gone) is fatal too.
    #[tokio::test]
    async fn dropped_stream_ends_the_loop() {
        let mut src = FakeSource::new(vec![Err(InvocationError::Dropped("closed"))]);
        let cancel = CancellationToken::new();
        assert!(run_update_loop(
            &mut src,
            |_: Arc<u32>| async { Ok(()) },
            &cancel,
            fast(),
            Duration::from_secs(3600)
        )
        .await
        .is_err());
        assert_eq!(src.next_calls, 1);
    }

    /// TG-03: transient errors back off and the loop keeps going.
    #[tokio::test]
    async fn transient_errors_back_off_then_recover() {
        let mut src = FakeSource::new(vec![
            Err(rpc(500, "INTERNAL")),
            Err(rpc(500, "INTERNAL")),
            Ok(7),
        ]);
        let cancel = CancellationToken::new();
        let mut seen = Vec::new();
        let started = std::time::Instant::now();
        let run = run_update_loop(
            &mut src,
            |u: Arc<u32>| {
                seen.push(*u);
                async { Ok(()) }
            },
            &cancel,
            Backoff {
                base: Duration::from_millis(20),
                max: Duration::from_millis(40),
            },
            Duration::from_secs(3600),
        );
        // The fake waits forever after its script: stop it once drained.
        let stopper = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            cancel.cancel();
        };
        let (result, ()) = tokio::join!(run, stopper);
        result.unwrap();
        assert_eq!(seen, vec![7]);
        assert!(started.elapsed() >= Duration::from_millis(60));
        // persisted once on cancel, never after the errors
        assert_eq!(src.persisted, 1);
    }

    /// #185: an update whose handling waits for the network does not hold
    /// back a stop; it is not marked as read, so it comes back.
    #[tokio::test(start_paused = true)]
    async fn cancel_interrupts_a_slow_update() {
        let mut src = FakeSource::new(vec![Ok(1)]);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let run = async {
            loop {
                // The cancelled token may win over the queued update.
                if src.queue.is_empty() {
                    break;
                }
                run_update_loop(
                    &mut src,
                    |_| std::future::pending(),
                    &cancel,
                    Backoff::default(),
                    Duration::from_secs(3600),
                )
                .await
                .unwrap();
            }
        };
        tokio::time::timeout(IN_FLIGHT_GRACE * 2, run)
            .await
            .expect("the loop ends");
        assert_eq!(src.persisted, 0);
    }
}
