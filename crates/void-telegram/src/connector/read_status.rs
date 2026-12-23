//! Whether the others read the user's messages. Telegram gives a position for
//! each chat: everything up to it was read, by someone when it is a group. It
//! says neither who in a group, nor that a message reached a phone.

use grammers_session::types::PeerId;
use grammers_tl_types as tl;
use tracing::debug;

use void_core::db::Database;
use void_core::models::{ConversationKind, Delivery, DeliveryStatus, Message, DELIVERY};

use super::ids;

/// Own messages looked at when the position moves.
const LATEST: usize = 500;

fn namespace(connection_id: &str) -> String {
    format!("{connection_id}/read-outbox")
}

/// The last position known for a chat.
pub(crate) fn position(
    db: &Database,
    connection_id: &str,
    chat_id: &str,
) -> anyhow::Result<Option<i32>> {
    let position = db.get_sync_state(&namespace(connection_id), chat_id)?;
    Ok(position.and_then(|p| p.parse().ok()))
}

/// Say of a message being stored whether it was read. Those of others and the
/// posts of a channel have no status.
pub(crate) fn set(msg: &mut Message, id: i32, kind: ConversationKind, read_up_to: Option<i32>) {
    if msg.is_from_me != Some(true) || kind == ConversationKind::Channel {
        return;
    }
    let delivery = if read_up_to.is_some_and(|position| id <= position) {
        Delivery::new(DeliveryStatus::Read, None)
    } else {
        Delivery::new(DeliveryStatus::Sent, Some(msg.timestamp))
    };
    msg.metadata.get_or_insert_with(|| serde_json::json!({}))[DELIVERY] =
        serde_json::json!(delivery);
}

pub(crate) fn apply_update(
    db: &Database,
    connection_id: &str,
    update: &tl::enums::Update,
) -> anyhow::Result<()> {
    let (chat, max_id) = match update {
        tl::enums::Update::ReadHistoryOutbox(u) => (PeerId::from(&u.peer), u.max_id),
        tl::enums::Update::ReadChannelOutbox(u) => {
            (PeerId::channel_unchecked(u.channel_id), u.max_id)
        }
        _ => return Ok(()),
    };
    let now = chrono::Utc::now().timestamp();
    read_up_to(db, connection_id, &chat.to_string(), max_id, Some(now))
}

/// The others read the chat up to `max_id`, at `at` when it just happened. A
/// message that arrives later finds the position stored.
pub(crate) fn read_up_to(
    db: &Database,
    connection_id: &str,
    chat_id: &str,
    max_id: i32,
    at: Option<i64>,
) -> anyhow::Result<()> {
    if position(db, connection_id, chat_id)?.is_none_or(|known| known < max_id) {
        db.set_sync_state(&namespace(connection_id), chat_id, &max_id.to_string())?;
    }
    let conversation = ids::conversation_row_id(connection_id, chat_id);
    let is_channel = db
        .get_conversation(&conversation)?
        .is_none_or(|c| c.kind == ConversationKind::Channel);
    if is_channel {
        return Ok(());
    }
    let read = db.advance_own_messages(&conversation, LATEST, |m| {
        let id = ids::parse_message_external_id(&m.external_id, connection_id)?.msg_id();
        // One stored before void followed the status was read some day.
        let at = at.filter(|_| m.delivery().is_some());
        (id <= max_id).then(|| Delivery::new(DeliveryStatus::Read, at))
    })?;
    debug!(connection_id, chat_id, max_id, read, "telegram chat read");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::sync::{build_void_message, TgMessageFields};
    use super::*;
    use void_core::models::Conversation;

    fn chat(db: &Database, chat: &str, kind: ConversationKind) {
        db.upsert_conversation(&Conversation {
            id: ids::conversation_row_id("tg", chat),
            connection_id: "tg".into(),
            connector: "telegram".into(),
            external_id: ids::conversation_external_id("tg", chat),
            name: None,
            kind,
            last_message_at: None,
            unread_count: Some(0),
            is_muted: false,
            metadata: None,
        })
        .unwrap();
    }

    fn message(chat: &str, id: i32, outgoing: bool) -> Message {
        let fields = TgMessageFields {
            id,
            date: id.into(),
            outgoing,
            ..Default::default()
        };
        let conversation = ids::conversation_row_id("tg", chat);
        build_void_message(&fields, "tg", chat, &conversation)
    }

    fn receive(db: &Database, chat: &str, id: i32, kind: ConversationKind) {
        let mut message = message(chat, id, true);
        set(&mut message, id, kind, position(db, "tg", chat).unwrap());
        db.upsert_message(&message).unwrap();
    }

    fn status(db: &Database, chat: &str, id: i32) -> Option<DeliveryStatus> {
        let message = db.get_message_exact(&ids::message_row_id("tg", chat, id));
        message.unwrap().unwrap().delivery().map(|d| d.status)
    }

    fn read_direct(db: &Database, user_id: i64, max_id: i32) {
        let update = tl::types::UpdateReadHistoryOutbox {
            peer: tl::types::PeerUser { user_id }.into(),
            max_id,
            pts: 1,
            pts_count: 1,
        };
        apply_update(db, "tg", &update.into()).unwrap();
    }

    #[test]
    fn a_direct_chat_is_read_up_to_a_position() {
        use DeliveryStatus::*;
        let db = Database::open_in_memory().unwrap();
        for id in ["42", "43"] {
            chat(&db, id, ConversationKind::Dm);
        }
        for id in [8, 9, 10, 11] {
            receive(&db, "42", id, ConversationKind::Dm);
        }
        receive(&db, "43", 7, ConversationKind::Dm);
        db.upsert_message(&message("42", 5, false)).unwrap();
        assert_eq!(status(&db, "42", 9), Some(Sent));
        read_direct(&db, 42, 10);
        // Late, and lower.
        read_direct(&db, 42, 8);
        let read = [8, 9, 10, 11].map(|id| status(&db, "42", id).unwrap());
        assert_eq!(read, [Read, Read, Read, Sent]);
        assert_eq!(status(&db, "42", 5), None);
        assert_eq!(status(&db, "43", 7), Some(Sent));

        // Read before it arrives.
        read_direct(&db, 42, 12);
        receive(&db, "42", 12, ConversationKind::Dm);
        receive(&db, "42", 13, ConversationKind::Dm);
        assert_eq!(status(&db, "42", 12), Some(Read));
        assert_eq!(status(&db, "42", 13), Some(Sent));
    }

    #[test]
    fn a_group_is_read_by_someone_and_a_channel_has_no_status() {
        let db = Database::open_in_memory().unwrap();
        let group = PeerId::channel_unchecked(1234).to_string();
        let channel = PeerId::channel_unchecked(5678).to_string();
        chat(&db, &group, ConversationKind::Group);
        chat(&db, &channel, ConversationKind::Channel);
        receive(&db, &group, 3, ConversationKind::Group);
        receive(&db, &channel, 3, ConversationKind::Channel);
        for channel_id in [1234, 5678] {
            let update = tl::types::UpdateReadChannelOutbox {
                channel_id,
                max_id: 3,
            };
            apply_update(&db, "tg", &update.into()).unwrap();
        }
        assert_eq!(status(&db, &group, 3), Some(DeliveryStatus::Read));
        assert_eq!(status(&db, &channel, 3), None);
    }
}
