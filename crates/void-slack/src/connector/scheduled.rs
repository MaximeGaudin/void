//! Messages Slack holds until their time, and what is needed for those void
//! holds. See `void_core::scheduled`.

use std::sync::atomic::{AtomicBool, Ordering};

use void_core::db::Database;
use void_core::scheduled::{
    common_failure, unmarked, ScheduleOp, ScheduleReply, SendFailure, ServiceMessage,
};
use void_core::sync;

use super::SlackConnector;
use crate::error::SlackError;

/// Whether the store has every message up to now: Slack was read to the end,
/// and the socket is up since before that.
#[derive(Default)]
pub(crate) struct CaughtUp {
    live: AtomicBool,
    /// Slack was read while the socket was down: messages may be missing.
    read_too_early: AtomicBool,
}

impl CaughtUp {
    pub(crate) fn read_all(&self, db: &Database, connection_id: &str) {
        if self.live.load(Ordering::SeqCst) {
            sync::caught_up(db, connection_id);
        } else {
            self.read_too_early.store(true, Ordering::SeqCst);
        }
    }

    /// The socket is up. Whether Slack has to be read again.
    pub(crate) fn connected(&self) -> bool {
        self.live.store(true, Ordering::SeqCst);
        self.read_too_early.swap(false, Ordering::SeqCst)
    }

    pub(crate) fn disconnected(&self, db: &Database, connection_id: &str) {
        self.live.store(false, Ordering::SeqCst);
        sync::missed_something(db, connection_id);
    }
}

/// What an error proves. Slack says `internal_error` and the like for a
/// message it may have posted.
pub(super) fn failure(error: &anyhow::Error) -> SendFailure {
    let (inner, before) = unmarked(error);
    match inner.chain().find_map(|e| e.downcast_ref::<SlackError>()) {
        Some(SlackError::RateLimited(..)) => SendFailure::NotSent { retry_in: None },
        Some(SlackError::Api(code)) if code.contains("ratelimited") => {
            SendFailure::NotSent { retry_in: None }
        }
        Some(SlackError::Api(code)) if !is_server_failure(code) => SendFailure::Refused,
        _ if before => SendFailure::NotSent { retry_in: None },
        _ => common_failure(inner),
    }
}

fn is_server_failure(code: &str) -> bool {
    [
        "internal_error",
        "fatal_error",
        "service_unavailable",
        "request_timeout",
    ]
    .iter()
    .any(|c| code.contains(c))
}

/// Channel and thread of a target.
fn address(target: &str, reply: Option<bool>) -> (&str, Option<&str>) {
    match (reply, target.split_once(':')) {
        (Some(in_thread), Some((channel, ts))) => {
            (channel, in_thread.then(|| super::ids::message_ts(ts)))
        }
        _ => (target, None),
    }
}

impl SlackConnector {
    pub(super) async fn scheduled(&self, op: &ScheduleOp) -> anyhow::Result<ScheduleReply> {
        match op {
            ScheduleOp::Schedule {
                target,
                reply,
                text,
                send_at,
            } => {
                let (channel, thread_ts) = address(target, *reply);
                let answer = self
                    .schedule_message(channel, text, *send_at, thread_ts)
                    .await?;
                let service_id = answer.scheduled_message_id.unwrap_or_default();
                Ok(ScheduleReply::Scheduled {
                    service_id,
                    conversation: answer.channel,
                })
            }
            // Slack only deletes them.
            ScheduleOp::Edit { .. } => Ok(ScheduleReply::NotSupported),
            ScheduleOp::Delete { target, service_id } => {
                let channel = target.split_once(':').map_or(target.as_str(), |(c, _)| c);
                let deleting = self.api.chat_delete_scheduled_message(channel, service_id);
                match crate::api::at_most_once(deleting).await {
                    Ok(()) => Ok(ScheduleReply::Done),
                    Err(e) if e.to_string().contains("invalid_scheduled_message_id") => {
                        Err(anyhow::Error::new(e).context(
                            "Slack no longer lets go of this message: it posts it within a \
                             minute, has posted it, or it was deleted",
                        ))
                    }
                    Err(e) => Err(e.into()),
                }
            }
            ScheduleOp::List { .. } => {
                let messages = self.api.chat_scheduled_messages().await?;
                let messages = messages.into_iter().map(|m| ServiceMessage {
                    service_id: m.id,
                    conversation: m.channel_id,
                    text: m.text,
                    send_at: m.post_at,
                });
                Ok(ScheduleReply::Held {
                    messages: messages.collect(),
                })
            }
        }
    }
}
