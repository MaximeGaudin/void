//! Why a WhatsApp connection stopped, and what the daemon should do about it.
//!
//! wa-rs ends its run loop by itself when auto-reconnect is disabled, which it
//! does on a logout, a replaced stream, an outdated client, a temporary ban and
//! most connect failures. The task then completes normally, so without this
//! module the connector returned `Ok(())` and the supervisor took that for a
//! clean stop: WhatsApp silently stopped syncing for the life of the daemon.

use wa_rs::types::events::Event;

/// A terminal event seen on the connection: after it, wa-rs will not reconnect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TerminalReason {
    /// The device was unlinked (from the phone, or expired by WhatsApp).
    LoggedOut(String),
    /// Another client connected with the same paired session.
    StreamReplaced,
    /// WhatsApp rejects this client version.
    ClientOutdated,
    /// The account is temporarily banned.
    TemporaryBan(String),
    /// Any other connect failure wa-rs will not retry.
    ConnectFailure(String),
}

impl TerminalReason {
    /// The terminal reason carried by `event`, if any.
    pub(crate) fn from_event(event: &Event) -> Option<Self> {
        match event {
            Event::LoggedOut(lo) => Some(Self::LoggedOut(format!(
                "logged out ({}, code {})",
                if lo.on_connect {
                    "rejected on connect"
                } else {
                    "while connected"
                },
                lo.reason.code()
            ))),
            Event::StreamReplaced(_) => Some(Self::StreamReplaced),
            Event::ClientOutdated(_) => Some(Self::ClientOutdated),
            Event::TemporaryBan(ban) => Some(Self::TemporaryBan(format!(
                "{} (expires in {}s)",
                ban.code,
                ban.expire.num_seconds()
            ))),
            Event::ConnectFailure(cf) if cf.reason.is_logged_out() => Some(Self::LoggedOut(
                format!("connect failure {}: {}", cf.reason.code(), cf.message),
            )),
            Event::ConnectFailure(cf) if !cf.reason.should_reconnect() => Some(
                Self::ConnectFailure(format!("code {}: {}", cf.reason.code(), cf.message)),
            ),
            _ => None,
        }
    }
}

impl std::fmt::Display for TerminalReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LoggedOut(detail) => write!(
                f,
                "WhatsApp logged this device out ({detail}). Run `void setup` to pair it again."
            ),
            Self::StreamReplaced => write!(
                f,
                "another client took over this WhatsApp session (stream replaced). \
                 Is a second `void sync` or a CLI command connected with the same session?"
            ),
            Self::ClientOutdated => write!(
                f,
                "WhatsApp rejected this client as outdated. Update void (`void update`)."
            ),
            Self::TemporaryBan(detail) => {
                write!(f, "WhatsApp temporarily banned this account: {detail}")
            }
            Self::ConnectFailure(detail) => {
                write!(f, "WhatsApp refused the connection ({detail})")
            }
        }
    }
}

/// Outcome of a `start_sync` run once the wa-rs task has finished.
///
/// A cancelled run is a clean stop. Anything else is an error: the supervisor
/// must see it, report it and restart with backoff, instead of logging "sync
/// stopped cleanly" and never syncing WhatsApp again.
pub(crate) fn classify_bot_exit(
    last_terminal: Option<&TerminalReason>,
    cancelled: bool,
) -> anyhow::Result<()> {
    if cancelled {
        return Ok(());
    }
    match last_terminal {
        Some(reason) => Err(anyhow::anyhow!("{reason}")),
        None => Err(anyhow::anyhow!(
            "WhatsApp connection loop ended unexpectedly without a reason"
        )),
    }
}

/// Longest wait for each of the two steps of [`close`]; together they stay
/// below [`STOP_LIMIT`](void_core::sync::STOP_LIMIT).
const CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Disconnect a client and wait for its connection task to end. The task is
/// detached: dropping its handle would leave it connected. Returns `false`
/// when it had to be aborted.
pub(crate) async fn close(
    disconnect: impl std::future::Future<Output = ()>,
    task: &mut tokio::task::JoinHandle<()>,
) -> bool {
    if tokio::time::timeout(CLOSE_TIMEOUT, disconnect)
        .await
        .is_err()
    {
        tracing::warn!("WhatsApp did not disconnect in time");
    }
    if task.is_finished() {
        return true;
    }
    if tokio::time::timeout(CLOSE_TIMEOUT, &mut *task)
        .await
        .is_err()
    {
        tracing::warn!("WhatsApp connection still running after disconnect, aborting it");
        task.abort();
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #167: the run must not return while its connection is still open.
    #[tokio::test(start_paused = true)]
    async fn close_waits_for_the_connection_task() {
        let stop = std::sync::Arc::new(tokio::sync::Notify::new());
        let ended = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut task = tokio::spawn({
            let (stop, ended) = (stop.clone(), ended.clone());
            async move {
                stop.notified().await;
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                ended.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        });
        assert!(close(async { stop.notify_one() }, &mut task).await);
        assert!(ended.load(std::sync::atomic::Ordering::SeqCst));

        // A connection that does not end is aborted.
        let mut stuck = tokio::spawn(std::future::pending::<()>());
        assert!(!close(async {}, &mut stuck).await);
        assert!(stuck.await.unwrap_err().is_cancelled());
    }
    use wa_rs::types::events::{
        ClientOutdated, ConnectFailure, ConnectFailureReason, LoggedOut, StreamReplaced,
        TempBanReason, TemporaryBan,
    };

    #[test]
    fn cancelled_run_is_a_clean_stop_even_after_a_terminal_event() {
        let reason = TerminalReason::StreamReplaced;
        assert!(classify_bot_exit(Some(&reason), true).is_ok());
        assert!(classify_bot_exit(None, true).is_ok());
    }

    #[test]
    fn logout_ends_the_run_with_an_error_that_says_how_to_recover() {
        let event = Event::LoggedOut(LoggedOut {
            on_connect: false,
            reason: ConnectFailureReason::LoggedOut,
        });
        let reason = TerminalReason::from_event(&event).expect("logout is terminal");
        assert!(matches!(reason, TerminalReason::LoggedOut(_)));
        let err = classify_bot_exit(Some(&reason), false).unwrap_err();
        assert!(err.to_string().contains("void setup"), "{err}");
    }

    #[test]
    fn uncancelled_exit_without_reason_is_still_an_error() {
        assert!(classify_bot_exit(None, false).is_err());
    }

    #[test]
    fn terminal_events_are_recognised() {
        assert_eq!(
            TerminalReason::from_event(&Event::StreamReplaced(StreamReplaced)),
            Some(TerminalReason::StreamReplaced)
        );
        assert_eq!(
            TerminalReason::from_event(&Event::ClientOutdated(ClientOutdated)),
            Some(TerminalReason::ClientOutdated)
        );
        let ban = Event::TemporaryBan(TemporaryBan {
            code: TempBanReason::BlockedByUsers,
            expire: chrono::Duration::seconds(60),
        });
        assert!(matches!(
            TerminalReason::from_event(&ban),
            Some(TerminalReason::TemporaryBan(_))
        ));
    }

    #[test]
    fn connect_failures_split_into_logout_retryable_and_fatal() {
        let failure = |reason| {
            Event::ConnectFailure(ConnectFailure {
                reason,
                message: "x".into(),
                raw: None,
            })
        };
        assert!(
            TerminalReason::from_event(&failure(ConnectFailureReason::MainDeviceGone))
                .is_some_and(|r| matches!(r, TerminalReason::LoggedOut(_)))
        );
        // wa-rs retries these itself: not terminal.
        assert_eq!(
            TerminalReason::from_event(&failure(ConnectFailureReason::ServiceUnavailable)),
            None
        );
        assert!(matches!(
            TerminalReason::from_event(&failure(ConnectFailureReason::ClientOutdated)),
            Some(TerminalReason::ConnectFailure(_))
        ));
    }

    #[test]
    fn ordinary_events_are_not_terminal() {
        assert_eq!(
            TerminalReason::from_event(&Event::Disconnected(wa_rs::types::events::Disconnected)),
            None
        );
    }
}
