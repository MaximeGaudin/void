//! `void messages --thread`: one thread, and what is known of its replies.

use std::path::Path;

use serde_json::{json, Value};
use void_core::config::VoidConfig;
use void_core::connector::FetchedThread;
use void_core::db::{Database, StoredReplies};
use void_core::models::{ConversationKind, Message};
use void_slack::connector::{ids, threads as slack};

use crate::commands::connector_factory;
use crate::commands::messages::Order;
use crate::commands::resolve::resolve_message;
use crate::service::writes::connection_of_message;

/// Read the thread of `message_id` from its service and store what is missing.
pub async fn fetch(
    db: &Database,
    cfg: &VoidConfig,
    store_path: &Path,
    message_id: &str,
) -> anyhow::Result<FetchedThread> {
    let message = resolve_message(db, message_id)?;
    check_has_threads(db, &message)?;
    let connection = connection_of_message(cfg, &message)?;
    let connector = connector_factory::build_outbound_connector(connection, store_path)?;
    connector.fetch_thread(db, &message).await
}

/// The thread of `message_id` as stored. `fetched`: what [`fetch`] just did.
pub fn read(
    db: &Database,
    message_id: &str,
    order: Order,
    resolve_mentions: bool,
    fetched: Option<FetchedThread>,
) -> anyhow::Result<Value> {
    let message = resolve_message(db, message_id)?;
    check_has_threads(db, &message)?;
    let is_slack = message.connector == void_slack::CONNECTOR_ID;
    let (mut messages, root_id) = if is_slack {
        slack_thread(db, &message)?
    } else {
        // The conversation is the thread.
        let all = db.list_messages(&message.conversation_id, i64::MAX, None, None)?;
        (all, None)
    };
    db.fill_mentions(&mut messages, resolve_mentions)?;
    let mut rows = with_reply_fields(db, &messages)?;
    let root = root_id
        .as_deref()
        .and_then(|id| messages.iter().position(|m| m.id == id));

    let mut missing = None;
    if is_slack {
        missing = match root {
            Some(i) => {
                let replies = messages.iter().enumerate();
                let stored = replies.filter(|(j, m)| *j != i && !m.is_deleted()).count();
                missing_replies(&messages[i], stored as i64)
            }
            // Its first message at least.
            None => Some(1),
        };
    }
    if let Some(fetched) = fetched {
        // The whole thread was read.
        missing = Some(fetched.left_to_sync as i64);
    }
    let of_root = |field: &str| root.map_or(Value::Null, |i| rows[i][field].clone());
    let thread = json!({
        "conversation_id": message.conversation_id,
        "root_id": root_id,
        "reply_count": of_root("reply_count"),
        "last_reply_at": of_root("last_reply_at"),
        "complete": missing.map(|n| n == 0),
        "missing": missing,
        "live": fetched.map(|f| json!({ "stored": f.stored, "left_to_sync": f.left_to_sync })),
    });

    if order == Order::Desc {
        rows.reverse();
        messages.reverse();
    }
    let total = rows.len();
    Ok(json!({
        "data": rows,
        "thread": thread,
        "pagination": {
            "current_page": 1,
            "page_size": total,
            "total_elements": total,
            "total_pages": 1,
            "has_more": false,
            "has_more_before": false,
            "has_more_after": false,
        },
        "error": null,
    }))
}

/// Refuse a message whose service has no threads: void groups the messages of
/// a chat by time, which is not one.
fn check_has_threads(db: &Database, message: &Message) -> anyhow::Result<()> {
    let is_thread = || -> anyhow::Result<bool> {
        let conversation = db.get_conversation(&message.conversation_id)?;
        Ok(conversation.is_some_and(|c| c.kind == ConversationKind::Thread))
    };
    if message.connector == void_slack::CONNECTOR_ID || is_thread()? {
        return Ok(());
    }
    anyhow::bail!(
        "message {} is not in a thread ({} conversation): read around it with --around",
        message.id,
        message.connector
    )
}

/// The messages of the Slack thread that holds `message`, in the order Slack
/// shows them, and the id of its first message, stored or not.
fn slack_thread(
    db: &Database,
    message: &Message,
) -> anyhow::Result<(Vec<Message>, Option<String>)> {
    let root_ts = ids::thread_root_ts(message);
    let context_id = ids::thread_context_id(&message.connection_id, root_ts);
    let root_id = if ids::message_ts(&message.external_id) == root_ts {
        message.id.clone()
    } else {
        let channel = db
            .get_conversation(&message.conversation_id)?
            .map(|c| c.external_id)
            .unwrap_or_default();
        ids::message_row_id(&message.connection_id, &channel, root_ts)
    };
    let mut messages = db.messages_of_context(&message.conversation_id, &context_id, &root_id)?;
    // Several replies of the same second were not always stored in order.
    // The fraction of a `ts` has a fixed length.
    messages.sort_by(|a, b| {
        let key = |m: &Message| (m.timestamp, ids::message_ts(&m.external_id).to_string());
        key(a).cmp(&key(b))
    });
    Ok((messages, Some(root_id)))
}

fn metadata_count(message: &Message, key: &str) -> Option<i64> {
    message.metadata.as_ref()?.get(key)?.as_i64()
}

/// How many replies of the thread started by `root` are not stored, as far as
/// Slack said; `None` when it did not.
fn missing_replies(root: &Message, stored: i64) -> Option<i64> {
    let count = metadata_count(root, slack::META_REPLY_COUNT)?;
    let left_out = metadata_count(root, slack::META_REPLIES_NOT_STORED).unwrap_or(0);
    Some((count - left_out - stored).max(0))
}

/// `messages` as rows, with `reply_count` and `last_reply_at` on the first
/// message of each Slack thread.
pub fn with_reply_fields(db: &Database, messages: &[Message]) -> anyhow::Result<Vec<Value>> {
    let mut rows = messages
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<Vec<_>, _>>()?;
    add_reply_fields(db, messages, &mut rows)?;
    Ok(rows)
}

/// See [`with_reply_fields`]; `rows[i]` is the row of `messages[i]`.
pub fn add_reply_fields(
    db: &Database,
    messages: &[Message],
    rows: &mut [Value],
) -> anyhow::Result<()> {
    // The `context_id` its replies have, for a message that is no reply.
    let thread_of = |m: &Message| -> Option<String> {
        if m.connector != void_slack::CONNECTOR_ID {
            return None;
        }
        let ts = ids::message_ts(&m.external_id);
        (ids::thread_root_ts(m) == ts).then(|| ids::thread_context_id(&m.connection_id, ts))
    };
    let contexts: Vec<String> = messages.iter().filter_map(thread_of).collect();
    let stored = db.stored_replies(&contexts)?;
    for (message, row) in messages.iter().zip(rows) {
        let Some(context_id) = thread_of(message) else {
            continue;
        };
        let replies = stored
            .get(&(message.conversation_id.clone(), context_id))
            .copied()
            .unwrap_or_default();
        if let Some((count, last_at)) = reply_state(message, replies) {
            row["reply_count"] = json!(count);
            row["last_reply_at"] = json!(last_at
                .and_then(|ts| chrono::DateTime::<chrono::Utc>::from_timestamp(ts, 0))
                .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)));
        }
    }
    Ok(())
}

/// Number of replies and time of the last one: what Slack said, or what is
/// stored when that is more. `None` for a message without any reply.
fn reply_state(root: &Message, stored: StoredReplies) -> Option<(i64, Option<i64>)> {
    let known = metadata_count(root, slack::META_REPLY_COUNT).unwrap_or(0);
    let count = known.max(stored.count);
    if count == 0 {
        return None;
    }
    let latest = root
        .metadata
        .as_ref()
        .and_then(|m| m.get(slack::META_LATEST_REPLY))
        .and_then(Value::as_str)
        .and_then(|ts| ts.split('.').next()?.parse().ok());
    let last_stored = (stored.count > 0).then_some(stored.last_at);
    Some((count, latest.max(last_stored)))
}
