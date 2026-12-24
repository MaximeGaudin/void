//! Messages Slack holds until their time, and what is needed for those void
//! holds. See `void_core::scheduled`.

use std::sync::{Mutex, MutexGuard};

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
pub(crate) struct CaughtUp(Mutex<Socket>);

#[derive(Default)]
struct Socket {
    connections: u64,
    live: bool,
}

impl CaughtUp {
    fn socket(&self) -> MutexGuard<'_, Socket> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The connection of the socket that is up, to take before reading Slack.
    pub(crate) fn session(&self) -> Option<u64> {
        let socket = self.socket();
        socket.live.then_some(socket.connections)
    }

    /// Slack was read to the end, from when `session` was up. Another one, or
    /// none, may have let messages through: each connection reads again.
    /// `as_of`: when the reading started.
    pub(crate) fn read_all(
        &self,
        db: &Database,
        connection_id: &str,
        session: Option<u64>,
        as_of: i64,
    ) {
        if session.is_some() && session == self.session() {
            sync::caught_up(db, connection_id, as_of);
        }
    }

    /// Slack delivers events from now on.
    pub(crate) fn connected(&self) {
        let mut socket = self.socket();
        socket.connections += 1;
        socket.live = true;
    }

    pub(crate) fn disconnected(&self, db: &Database, connection_id: &str) {
        self.socket().live = false;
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
