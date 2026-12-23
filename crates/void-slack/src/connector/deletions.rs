//! Messages deleted in Slack while void was not connected.
//!
//! A deleted message with replies leaves a tombstone in the history. Any other
//! one leaves nothing: it is stored here, and missing from a stretch of the
//! history (or of a thread) that was read whole.

use std::collections::{HashMap, HashSet};

use tracing::warn;

use void_core::db::Database;

use crate::api::SlackMessage;
use crate::connector::ids::{message_row_id, message_ts, thread_root_ts};
use crate::connector::socket_mode::TOMBSTONE_SUBTYPE;
use crate::connector::sync::ts_sort_key;
use crate::connector::SlackConnector;
use crate::error::SlackError;

/// Missing messages looked up one by one in a conversation, at most. The
/// others wait for the next pass.
const MAX_LOOKUPS: usize = 50;

/// The `ts` of the messages of a conversation, stored before it was read.
#[derive(Default)]
pub(crate) struct StoredBefore {
    top_level: Vec<String>,
    /// Replies by `ts` of their parent.
    replies: HashMap<String, Vec<String>>,
}

impl StoredBefore {
    pub(crate) fn load(db: &Database, conversation_id: &str, since: i64) -> anyhow::Result<Self> {
        let mut stored = Self::default();
        for msg in db.list_messages(conversation_id, 10_000, Some(since), None)? {
            if msg.is_deleted() {
                continue;
            }
            let ts = message_ts(&msg.external_id).to_string();
            let parent = thread_root_ts(&msg);
            if parent == ts {
                stored.top_level.push(ts);
            } else {
                let replies = stored.replies.entry(parent.to_string()).or_default();
                replies.push(ts);
            }
        }
        Ok(stored)
    }

    /// Whether a reply is stored in the thread of `parent`.
    pub(crate) fn has_replies(&self, parent: &str) -> bool {
        self.replies.contains_key(parent)
    }

    /// Whether `parent`, as Slack returns it, has lost a stored reply. Without
    /// asking for the thread it can only be told by the number of replies and
    /// by the last one.
    pub(crate) fn lost_reply(&self, parent: &SlackMessage) -> bool {
        let Some(stored) = self.replies.get(&parent.ts) else {
            return false;
        };
        let latest = parent.latest_reply.as_deref().map(ts_sort_key);
        stored.len() > parent.reply_count.unwrap_or(0) as usize
            || stored.iter().map(|ts| ts_sort_key(ts)).max() > latest
    }

    /// Stored messages from `from` on that `read`, the history from there to
    /// now, does not have.
    pub(crate) fn missing_from_history(
        &self,
        read: &[SlackMessage],
        from: (i64, i64),
    ) -> Vec<String> {
        missing(&self.top_level, read, from)
    }

    /// Same for the replies after `from` in the thread of `parent`.
    pub(crate) fn missing_from_thread(
        &self,
        parent: &str,
        read: &[SlackMessage],
        from: (i64, i64),
    ) -> Vec<String> {
        self.replies
            .get(parent)
            .map_or_else(Vec::new, |stored| missing(stored, read, from))
    }
}

fn missing(stored: &[String], read: &[SlackMessage], from: (i64, i64)) -> Vec<String> {
    let read: HashSet<&str> = read.iter().map(|m| m.ts.as_str()).collect();
    stored
        .iter()
        .filter(|ts| ts_sort_key(ts) >= from && !read.contains(ts.as_str()))
        .cloned()
        .collect()
}

impl SlackConnector {
    /// Delete the messages of `missing` that Slack does not have any more. Each
    /// one is asked for by itself: a history cut short by Slack must not empty
    /// the store. Returns `false` when there was no answer for all of them.
    pub(crate) async fn delete_missing(
        &self,
        db: &Database,
        channel_id: &str,
        missing: &[String],
        now: i64,
    ) -> bool {
        for ts in missing.iter().take(MAX_LOOKUPS) {
            match self.api.get_single_message(channel_id, ts).await {
                Ok(Some(msg)) if msg.subtype.as_deref() != Some(TOMBSTONE_SUBTYPE) => {}
                Ok(_) => {
                    // The parent's count of replies is already up to date.
                    let id = message_row_id(&self.connection_id, channel_id, ts);
                    if let Err(e) = db.mark_message_deleted(&id, now) {
                        warn!(channel_id, ts, error = %e, "failed to delete Slack message");
                    }
                }
                Err(e) => {
                    warn!(channel_id, ts, error = %e, "cannot tell whether a Slack message was deleted");
                    if is_unanswered(&e) {
                        return false;
                    }
                }
            }
        }
        true
    }
}

/// The network is down, or a rate limit does not end: asking again for
/// something else is of no use now.
pub(crate) fn is_unanswered(error: &SlackError) -> bool {
    matches!(error, SlackError::Http(_) | SlackError::RateLimited(..))
}

/// Slack has no thread there: its messages were all deleted.
pub(crate) fn is_thread_gone(error: &SlackError) -> bool {
    matches!(error, SlackError::Api(e) if e.contains("thread_not_found"))
}
