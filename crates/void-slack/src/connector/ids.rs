//! Slack message identity stored in the database.
//!
//! A message `ts` is only unique inside its channel, so a message's
//! `external_id` is `<channel_id>:<ts>` and its row id
//! `<connection_id>-<channel_id>-<ts>`. Rows written before that format
//! (`external_id = <ts>`, id `<connection_id>-<ts>`) are migrated once by
//! [`migrate_message_identity`]; every connector operation accepts both
//! forms, so a row not yet migrated keeps working.

use tracing::{info, warn};
use void_core::db::Database;
use void_core::models::Message;

/// `sync_state` key recording that legacy message ids were migrated.
const IDENTITY_MIGRATED_KEY: &str = "message_identity_v2";

/// `external_id` of the message `ts` in `channel_id`.
pub fn message_external_id(channel_id: &str, ts: &str) -> String {
    format!("{channel_id}:{ts}")
}

/// Row id of the message `ts` in `channel_id`.
pub fn message_row_id(connection_id: &str, channel_id: &str, ts: &str) -> String {
    format!("{connection_id}-{channel_id}-{ts}")
}

/// `context_id` of the messages of the thread started by the message `root_ts`.
pub fn thread_context_id(connection_id: &str, root_ts: &str) -> String {
    format!("{connection_id}-thread-{root_ts}")
}

/// The `ts` of the first message of the thread that holds `message`: its own
/// when it is not a reply.
pub fn thread_root_ts(message: &Message) -> &str {
    let stored = message
        .metadata
        .as_ref()
        .and_then(|m| m.get("thread_ts"))
        .and_then(|v| v.as_str());
    let from_context = || {
        let context = message.context_id.as_deref()?;
        context
            .strip_prefix(&message.connection_id)?
            .strip_prefix("-thread-")
    };
    stored
        .or_else(from_context)
        .unwrap_or_else(|| message_ts(&message.external_id))
}

/// The Slack `ts` of a message external id, whether it is `<channel>:<ts>`
/// or a bare legacy `ts`.
pub fn message_ts(external_id: &str) -> &str {
    external_id
        .rsplit_once(':')
        .map_or(external_id, |(_, ts)| ts)
}

/// The `ts` a Slack row id points at: `<conn>-<channel>-<ts>` or the legacy
/// `<conn>-<ts>`. `None` when `row_id` is not a message of `connection_id`.
pub fn ts_from_row_id<'a>(row_id: &'a str, connection_id: &str) -> Option<&'a str> {
    let rest = row_id.strip_prefix(connection_id)?.strip_prefix('-')?;
    let ts = rest.rsplit_once('-').map_or(rest, |(_, ts)| ts);
    (!ts.is_empty()).then_some(ts)
}

/// Rewrite messages stored with the legacy identity (bare `ts`) so that
/// they carry their channel id. Runs once per connection; returns the
/// number of rows rewritten. A legacy row whose new identity is already
/// taken (stored again since) is merged into it, keeping its archived state.
pub(crate) fn migrate_message_identity(
    db: &Database,
    connection_id: &str,
) -> anyhow::Result<usize> {
    if db
        .get_sync_state(connection_id, IDENTITY_MIGRATED_KEY)?
        .is_some()
    {
        return Ok(0);
    }
    let mut rewritten = 0usize;
    for conv in db.list_conversations(Some(connection_id), Some("slack"), i64::MAX, true)? {
        let channel_id = conv.external_id.as_str();
        for msg in db.list_messages(&conv.id, i64::MAX, None, None)? {
            if msg.conversation_id != conv.id
                || msg.connection_id != connection_id
                || msg.external_id.contains(':')
            {
                continue;
            }
            let ts = msg.external_id.as_str();
            let reply_to_id = msg.reply_to_id.as_deref().map(|r| {
                match ts_from_row_id(r, connection_id) {
                    // Legacy parent id `<conn>-<ts>`: the parent is in this channel.
                    Some(parent) if r == format!("{connection_id}-{parent}") => {
                        message_row_id(connection_id, channel_id, parent)
                    }
                    _ => r.to_string(),
                }
            });
            let new_ext = message_external_id(channel_id, ts);
            let new_id = message_row_id(connection_id, channel_id, ts);
            if db.rekey_message(&msg.id, &new_id, &new_ext, reply_to_id.as_deref())? {
                rewritten += 1;
            } else {
                warn!(
                    connection_id,
                    old = %msg.external_id,
                    new = %new_ext,
                    "slack message already stored under its new id, merging legacy row"
                );
                db.merge_duplicate_message(&msg.id, &new_ext)?;
            }
        }
    }
    db.set_sync_state(connection_id, IDENTITY_MIGRATED_KEY, "1")?;
    if rewritten > 0 {
        info!(
            connection_id,
            rewritten, "migrated slack message ids to include the channel id"
        );
    }
    Ok(rewritten)
}

#[cfg(test)]
mod tests {
    use super::*;
    use void_core::models::{Conversation, ConversationKind, Message};

    #[test]
    fn ts_accepts_both_forms() {
        assert_eq!(message_ts("C1:1700000000.000100"), "1700000000.000100");
        assert_eq!(message_ts("1700000000.000100"), "1700000000.000100");
        assert_eq!(
            ts_from_row_id("sl-C1-1700000000.000100", "sl"),
            Some("1700000000.000100")
        );
        assert_eq!(
            ts_from_row_id("sl-1700000000.000100", "sl"),
            Some("1700000000.000100")
        );
        assert_eq!(ts_from_row_id("other-1.2", "sl"), None);
    }

    fn conv(db: &Database, channel: &str) -> String {
        let c = Conversation {
            id: format!("sl-{channel}"),
            connection_id: "sl".into(),
            connector: "slack".into(),
            external_id: channel.into(),
            name: None,
            kind: ConversationKind::Channel,
            last_message_at: None,
            unread_count: None,
            is_muted: false,
            metadata: None,
        };
        db.upsert_conversation(&c).unwrap();
        c.id
    }

    fn msg(id: &str, conv_id: &str, external_id: &str, reply_to: Option<&str>) -> Message {
        Message {
            id: id.into(),
            conversation_id: conv_id.into(),
            connection_id: "sl".into(),
            connector: "slack".into(),
            external_id: external_id.into(),
            sender: "U1".into(),
            sender_name: None,
            sender_avatar_url: None,
            body: Some(id.into()),
            timestamp: 1,
            synced_at: None,
            is_archived: false,
            is_saved: false,
            reply_to_id: reply_to.map(Into::into),
            media_type: None,
            metadata: None,
            context_id: None,
            context: None,
            is_from_me: None,
            is_read: None,
            mentions: None,
        }
    }

    #[test]
    fn same_ts_in_two_channels_gives_two_rows() {
        let db = Database::open_in_memory().unwrap();
        let a = conv(&db, "C1");
        let b = conv(&db, "C2");
        let ts = "1700000000.000100";
        for (conv_id, channel) in [(&a, "C1"), (&b, "C2")] {
            db.upsert_message(&msg(
                &message_row_id("sl", channel, ts),
                conv_id,
                &message_external_id(channel, ts),
                None,
            ))
            .unwrap();
        }
        assert_eq!(db.list_messages(&a, 10, None, None).unwrap().len(), 1);
        assert_eq!(db.list_messages(&b, 10, None, None).unwrap().len(), 1);
    }

    #[test]
    fn migration_merges_a_message_stored_again_without_unarchiving_it() {
        let db = Database::open_in_memory().unwrap();
        let a = conv(&db, "C1");
        let mut legacy = msg("sl-1.1", &a, "1.1", None);
        legacy.is_archived = true;
        db.upsert_message(&legacy).unwrap();
        db.upsert_message(&msg("sl-C1-1.1", &a, "C1:1.1", None))
            .unwrap();

        migrate_message_identity(&db, "sl").unwrap();
        assert!(db.get_message("sl-1.1").unwrap().is_none());
        assert!(db.get_message("sl-C1-1.1").unwrap().unwrap().is_archived);
    }

    #[test]
    fn migration_rewrites_legacy_rows_once() {
        let db = Database::open_in_memory().unwrap();
        let a = conv(&db, "C1");
        db.upsert_message(&msg("sl-1.1", &a, "1.1", None)).unwrap();
        db.upsert_message(&msg("sl-1.2", &a, "1.2", Some("sl-1.1")))
            .unwrap();
        // Already in the new format: untouched.
        db.upsert_message(&msg("sl-C1-1.3", &a, "C1:1.3", None))
            .unwrap();

        assert_eq!(migrate_message_identity(&db, "sl").unwrap(), 2);
        let m = db.get_message("sl-C1-1.1").unwrap().unwrap();
        assert_eq!(m.external_id, "C1:1.1");
        let m = db.get_message("sl-C1-1.2").unwrap().unwrap();
        assert_eq!(m.reply_to_id.as_deref(), Some("sl-C1-1.1"));
        assert!(db.get_message("sl-1.1").unwrap().is_none());
        assert!(db.get_message("sl-C1-1.3").unwrap().is_some());

        assert_eq!(migrate_message_identity(&db, "sl").unwrap(), 0);
    }
}
