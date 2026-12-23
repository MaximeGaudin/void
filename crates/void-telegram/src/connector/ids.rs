//! Telegram identity formats stored in the database.
//!
//! Channels and supergroups number their messages from 1 each, so a message
//! id is only unique inside its chat: every message identity carries the
//! chat id (`telegram_<conn>_<chat>_<msg>`). Rows written before that format
//! (`telegram_<conn>_<msg>`) are migrated once by [`migrate_message_identity`].

use tracing::{info, warn};
use void_core::db::Database;

/// `sync_state` key recording that legacy message ids were migrated.
const IDENTITY_MIGRATED_KEY: &str = "message_identity_v2";

/// `sync_state` key of the one dialog re-walk that follows the migration:
/// [`REWALK_PENDING`] until a re-walk completed, then [`REWALK_DONE`].
///
/// Messages of different chats that shared a numeric id overwrote each other
/// before the migration; the local rows cannot tell which content belongs
/// where, but Telegram still has every message. One re-walk of the recent
/// history fetches them again under their new ids and rewrites the rows that
/// hold another chat's content.
pub(crate) const IDENTITY_REWALK_KEY: &str = "message_identity_v2_rewalk";
pub(crate) const REWALK_PENDING: &str = "pending";
pub(crate) const REWALK_DONE: &str = "done";

pub(crate) fn conversation_external_id(connection_id: &str, chat_id: &str) -> String {
    format!("telegram_{connection_id}_{chat_id}")
}

pub(crate) fn conversation_row_id(connection_id: &str, chat_id: &str) -> String {
    format!("{connection_id}-{chat_id}")
}

pub(crate) fn message_external_id(connection_id: &str, chat_id: &str, msg_id: i32) -> String {
    format!("telegram_{connection_id}_{chat_id}_{msg_id}")
}

pub(crate) fn message_row_id(connection_id: &str, chat_id: &str, msg_id: i32) -> String {
    format!("{connection_id}-{chat_id}-{msg_id}")
}

/// A message external id, split into its parts.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum MessageRef {
    /// `telegram_<conn>_<chat>_<msg>`.
    Chat { chat_id: i64, msg_id: i32 },
    /// Legacy `telegram_<conn>_<msg>` (or a bare numeric id).
    Legacy { msg_id: i32 },
}

impl MessageRef {
    pub(crate) fn msg_id(&self) -> i32 {
        match self {
            MessageRef::Chat { msg_id, .. } | MessageRef::Legacy { msg_id } => *msg_id,
        }
    }
}

/// Parse a message external id of `connection_id` (prefix optional).
pub(crate) fn parse_message_external_id(raw: &str, connection_id: &str) -> Option<MessageRef> {
    let rest = super::send::strip_telegram_prefix(raw, connection_id);
    if let Ok(msg_id) = rest.parse::<i32>() {
        return Some(MessageRef::Legacy { msg_id });
    }
    let (chat, msg) = rest.rsplit_once('_')?;
    Some(MessageRef::Chat {
        chat_id: chat.parse().ok()?,
        msg_id: msg.parse().ok()?,
    })
}

/// Rewrite messages stored with the legacy id format so that they carry
/// their chat id. Runs once per connection; returns the number of rows
/// rewritten. Rows whose new identity is already taken (the message was
/// stored again under the new format) are dropped as duplicates.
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
    let conv_prefix = format!("telegram_{connection_id}_");
    let mut rewritten = 0usize;
    let mut dropped = 0usize;
    for conv in db.list_conversations(Some(connection_id), Some("telegram"), i64::MAX, true)? {
        let Some(chat_id) = conv.external_id.strip_prefix(&conv_prefix) else {
            continue;
        };
        for msg in db.list_messages(&conv.id, i64::MAX, None, None)? {
            if msg.conversation_id != conv.id || msg.connection_id != connection_id {
                continue;
            }
            let Some(MessageRef::Legacy { msg_id }) =
                parse_message_external_id(&msg.external_id, connection_id)
            else {
                continue;
            };
            if !msg.external_id.starts_with(&conv_prefix) {
                continue;
            }
            let reply_to_id = match msg.reply_to_id.as_deref() {
                Some(r) => match parse_message_external_id(r, connection_id) {
                    Some(MessageRef::Legacy { msg_id: reply }) => {
                        Some(message_external_id(connection_id, chat_id, reply))
                    }
                    _ => Some(r.to_string()),
                },
                None => None,
            };
            let new_ext = message_external_id(connection_id, chat_id, msg_id);
            let new_id = message_row_id(connection_id, chat_id, msg_id);
            if db.rekey_message(&msg.id, &new_id, &new_ext, reply_to_id.as_deref())? {
                rewritten += 1;
            } else {
                warn!(
                    connection_id,
                    old = %msg.external_id,
                    new = %new_ext,
                    "telegram message already stored under its new id, merging legacy row"
                );
                db.merge_duplicate_message(&msg.id, &new_ext)?;
                dropped += 1;
            }
        }
    }
    if rewritten + dropped > 0 {
        // Legacy rows existed, so some may have overwritten each other:
        // re-fetch the recent history once (see IDENTITY_REWALK_KEY).
        db.set_sync_state(connection_id, IDENTITY_REWALK_KEY, REWALK_PENDING)?;
    }
    db.set_sync_state(connection_id, IDENTITY_MIGRATED_KEY, "1")?;
    if rewritten > 0 {
        info!(
            connection_id,
            rewritten, "migrated telegram message ids to include the chat id"
        );
    }
    Ok(rewritten)
}

#[cfg(test)]
mod tests {
    use super::*;
    use void_core::models::{Conversation, ConversationKind, Message};

    #[test]
    fn parse_new_and_legacy_formats() {
        assert_eq!(
            parse_message_external_id("telegram_my_tg_-1001234567890_42", "my_tg"),
            Some(MessageRef::Chat {
                chat_id: -1001234567890,
                msg_id: 42
            })
        );
        assert_eq!(
            parse_message_external_id("telegram_my_tg_42", "my_tg"),
            Some(MessageRef::Legacy { msg_id: 42 })
        );
        assert_eq!(
            parse_message_external_id("42", "conn"),
            Some(MessageRef::Legacy { msg_id: 42 })
        );
        assert_eq!(parse_message_external_id("telegram_c_x_y", "c"), None);
    }

    #[test]
    fn ids_include_the_chat() {
        assert_eq!(
            message_external_id("c", "-100", 5),
            "telegram_c_-100_5".to_string()
        );
        assert_eq!(message_row_id("c", "-100", 5), "c--100-5");
        assert_ne!(
            message_external_id("c", "-100", 5),
            message_external_id("c", "-200", 5)
        );
    }

    fn conv(db: &Database, chat: &str) -> String {
        let c = Conversation {
            id: conversation_row_id("tg", chat),
            connection_id: "tg".into(),
            connector: "telegram".into(),
            external_id: conversation_external_id("tg", chat),
            name: None,
            kind: ConversationKind::Group,
            last_message_at: None,
            unread_count: None,
            is_muted: false,
            metadata: None,
        };
        db.upsert_conversation(&c).unwrap();
        c.id
    }

    fn legacy_msg(conv_id: &str, msg_id: i32, reply: Option<i32>) -> Message {
        Message {
            id: format!("tg-{msg_id}"),
            conversation_id: conv_id.into(),
            connection_id: "tg".into(),
            connector: "telegram".into(),
            external_id: format!("telegram_tg_{msg_id}"),
            sender: "1".into(),
            sender_name: None,
            sender_avatar_url: None,
            body: Some(format!("m{msg_id}")),
            timestamp: msg_id as i64,
            synced_at: None,
            is_archived: false,
            is_saved: false,
            reply_to_id: reply.map(|r| format!("telegram_tg_{r}")),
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
    fn migration_rewrites_legacy_rows_once() {
        let db = Database::open_in_memory().unwrap();
        let a = conv(&db, "-100111");
        let b = conv(&db, "-100222");
        db.upsert_message(&legacy_msg(&a, 7, None)).unwrap();
        db.upsert_message(&legacy_msg(&b, 8, Some(3))).unwrap();

        assert_eq!(migrate_message_identity(&db, "tg").unwrap(), 2);
        let m = db.get_message("tg--100111-7").unwrap().unwrap();
        assert_eq!(m.external_id, "telegram_tg_-100111_7");
        let m = db.get_message("tg--100222-8").unwrap().unwrap();
        assert_eq!(m.reply_to_id.as_deref(), Some("telegram_tg_-100222_3"));
        assert!(db.get_message("tg-7").unwrap().is_none());

        // Second run is a no-op.
        assert_eq!(migrate_message_identity(&db, "tg").unwrap(), 0);
        assert_eq!(
            db.get_sync_state("tg", IDENTITY_REWALK_KEY)
                .unwrap()
                .as_deref(),
            Some(REWALK_PENDING),
            "legacy rows schedule one history re-walk"
        );
    }

    #[test]
    fn migration_without_legacy_rows_schedules_no_rewalk() {
        let db = Database::open_in_memory().unwrap();
        conv(&db, "-100111");
        assert_eq!(migrate_message_identity(&db, "tg").unwrap(), 0);
        assert!(db
            .get_sync_state("tg", IDENTITY_REWALK_KEY)
            .unwrap()
            .is_none());
    }
}
