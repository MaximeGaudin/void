//! Slack threads: what the first message says of its replies, and reading a
//! thread again from Slack (`void messages --thread <id> --live`).

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};
use tracing::{debug, info};

use void_core::connector::FetchedThread;
use void_core::db::Database;
use void_core::models::Message;

use crate::api::SlackMessage;

use super::mapping::{map_message_cached, parse_ts};
use super::sync::{history_cursor_key, ts_sort_key};
use super::{ids, SlackConnector};

/// Metadata of the first message of a thread: how many replies Slack counts,
/// and the `ts` of the last one.
pub const META_REPLY_COUNT: &str = "reply_count";
pub const META_LATEST_REPLY: &str = "latest_reply";
/// Replies that void does not store (written by an app, for example), counted
/// when the whole thread was read. Kept by the core when the message is
/// synced again.
pub const META_REPLIES_NOT_STORED: &str = "replies_not_stored";

/// A reply more recent than this is left to the sync, which may be about to
/// store it.
const SYNC_DELAY_SECS: i64 = 60;

/// Write what `parent`, as returned by Slack, says of its replies.
pub(super) fn set_reply_state(metadata: &mut Value, parent: &SlackMessage) {
    if let Some(count) = parent.reply_count {
        metadata[META_REPLY_COUNT] = json!(count);
        if let Some(latest) = &parent.latest_reply {
            metadata[META_LATEST_REPLY] = json!(latest);
        }
    }
}

impl SlackConnector {
    /// Count a reply that just arrived on the stored first message. Nothing
    /// changes when Slack never told how many replies there are, or when its
    /// last count already includes this one.
    pub(super) fn count_new_reply(
        &self,
        db: &Database,
        channel_id: &str,
        reply: &SlackMessage,
    ) -> anyhow::Result<()> {
        let Some(root_ts) = reply.thread_ts.as_deref().filter(|ts| *ts != reply.ts) else {
            return Ok(());
        };
        let root_id = ids::message_row_id(&self.connection_id, channel_id, root_ts);
        db.edit_message_metadata(&root_id, |metadata| {
            let Some(count) = metadata[META_REPLY_COUNT].as_u64() else {
                return;
            };
            let latest = metadata[META_LATEST_REPLY].as_str();
            if latest.is_some_and(|l| ts_sort_key(l) >= ts_sort_key(&reply.ts)) {
                return;
            }
            metadata[META_REPLY_COUNT] = json!(count + 1);
            metadata[META_LATEST_REPLY] = json!(reply.ts);
        })?;
        Ok(())
    }

    /// Take a reply that was just deleted off the count of the stored first
    /// message, or the thread would look incomplete until Slack sends a new
    /// count. `reply` is the message as it was before.
    pub(super) fn uncount_deleted_reply(
        &self,
        db: &Database,
        channel_id: &str,
        reply: &Message,
        reply_ts: &str,
    ) -> anyhow::Result<()> {
        let root_ts = ids::thread_root_ts(reply);
        if root_ts == reply_ts {
            return Ok(());
        }
        let root_id = ids::message_row_id(&self.connection_id, channel_id, root_ts);
        db.edit_message_metadata(&root_id, |metadata| {
            if let Some(count) = metadata[META_REPLY_COUNT].as_u64() {
                metadata[META_REPLY_COUNT] = json!(count.saturating_sub(1));
            }
        })?;
        Ok(())
    }

    /// Carry over to `message` what is stored of its replies.
    pub(super) fn keep_reply_state(&self, db: &Database, message: &mut Message) {
        let stored = db.get_message_exact(&message.id).ok().flatten();
        let Some(Value::Object(stored)) = stored.and_then(|m| m.metadata) else {
            return;
        };
        if let Some(metadata) = message.metadata.as_mut() {
            for key in [META_REPLY_COUNT, META_LATEST_REPLY] {
                if let Some(value) = stored.get(key) {
                    metadata[key] = value.clone();
                }
            }
        }
    }

    /// Read the whole thread that holds `message` and store the replies that
    /// are missing, archived: they are history. A reply that the sync has yet
    /// to deliver is not stored, or it would arrive without its hooks and out
    /// of the inbox.
    pub(super) async fn read_thread(
        &self,
        db: &Database,
        message: &Message,
    ) -> anyhow::Result<FetchedThread> {
        let conversation = db
            .get_conversation(&message.conversation_id)?
            .ok_or_else(|| anyhow::anyhow!("no conversation {}", message.conversation_id))?;
        let channel_id = conversation.external_id.as_str();
        let root_ts = ids::thread_root_ts(message).to_string();
        info!(connection_id = %self.connection_id, channel_id, root_ts, "reading Slack thread");

        let found = self.all_replies(channel_id, &root_ts).await?;
        let (_, flags) = self.conversation_for_channel(db, channel_id).await?;
        self.load_self_user_id().await;

        let mut thread = FetchedThread::default();
        let mut missing = Vec::new();
        let mut not_stored = 0u64;
        let sync_owns = self.sync_boundary(db, &conversation.id, channel_id, &root_ts)?;
        for msg in &found {
            let external_id = ids::message_external_id(channel_id, &msg.ts);
            if db.message_exists(&self.connection_id, &external_id)? {
                continue;
            }
            let mut people = HashMap::new();
            if super::socket_mode::is_ingestable_subtype(msg.subtype.as_deref()) {
                if parse_ts(&msg.ts).unwrap_or(0) >= sync_owns {
                    thread.left_to_sync += 1;
                    continue;
                }
                if let Some(uid) = msg.user.as_deref() {
                    if let Some(user) = self.lookup_user(uid).await {
                        people.insert(uid.to_string(), user);
                    }
                }
            }
            match map_message_cached(msg, &flags, &conversation.id, &self.connection_id, &people) {
                Some(mapped) => missing.push(Message {
                    is_archived: true,
                    ..self.flag_own(&mapped)
                }),
                None => not_stored += u64::from(msg.ts != root_ts),
            }
        }
        thread.stored = void_core::hooks::without_hooks_sync(|| db.upsert_messages(&missing))?
            .into_iter()
            .filter(|new| *new)
            .count();

        if let Some(root) = found.iter().find(|m| m.ts == root_ts) {
            let replies = found.len() as u64 - 1;
            let root_id = ids::message_row_id(&self.connection_id, channel_id, &root_ts);
            db.edit_message_metadata(&root_id, |metadata| {
                set_reply_state(metadata, root);
                // The replies themselves were counted: that is more reliable.
                if replies > 0 || !metadata[META_REPLY_COUNT].is_null() {
                    metadata[META_REPLY_COUNT] = json!(replies);
                    metadata[META_REPLIES_NOT_STORED] = json!(not_stored);
                }
            })?;
        }
        debug!(
            stored = thread.stored,
            left_to_sync = thread.left_to_sync,
            "Slack thread read"
        );
        Ok(thread)
    }

    /// The first message of a thread and all its replies, as Slack has them.
    async fn all_replies(
        &self,
        channel_id: &str,
        root_ts: &str,
    ) -> anyhow::Result<Vec<SlackMessage>> {
        let mut found: Vec<SlackMessage> = Vec::new();
        let mut seen = HashSet::new();
        let mut cursor: Option<String> = None;
        loop {
            let page = self
                .api
                .conversations_replies(channel_id, root_ts, 200, None, cursor.as_deref())
                .await?;
            // Every page starts with the first message.
            found.extend(
                page.messages
                    .into_iter()
                    .filter(|m| seen.insert(m.ts.clone())),
            );
            let next = page
                .response_metadata
                .and_then(|m| m.next_cursor)
                .filter(|c| !c.is_empty());
            if !page.has_more.unwrap_or(false) || next.is_none() || next == cursor {
                return Ok(found);
            }
            cursor = next;
        }
    }

    /// From this time on, a message of the thread that is not stored is the
    /// sync's to deliver: it is more recent than what was last received, or the
    /// next catch-up reads that part of the thread again.
    fn sync_boundary(
        &self,
        db: &Database,
        conversation_id: &str,
        channel_id: &str,
        root_ts: &str,
    ) -> anyhow::Result<i64> {
        let now = chrono::Utc::now().timestamp();
        let received = db
            .latest_message_timestamp(&self.connection_id, crate::CONNECTOR_ID)?
            .unwrap_or(now);
        let boundary = received.min(now - SYNC_DELAY_SECS);
        let threads = self.recent_local_threads(db, conversation_id)?;
        if !threads.iter().any(|t| t == root_ts) {
            return Ok(boundary);
        }
        let caught_up = db
            .get_sync_state(&self.connection_id, &history_cursor_key(channel_id))?
            .and_then(|ts| parse_ts(&ts));
        Ok(caught_up.map_or(boundary, |ts| boundary.min(ts)))
    }
}
