//! What is read: telling Telegram, and following what the user reads in
//! another client.
//!
//! Telegram keeps one place per chat, the id of the last message read, and a
//! mark a client can put on a chat to show it as unread. Topics of a forum
//! have a place of their own, which is not followed.

use grammers_client::client::Client;
use grammers_session::types::{PeerId, PeerKind, PeerRef};
use grammers_tl_types as tl;
use tracing::debug;

use void_core::db::{Database, ReadPlace};

use super::ids;

/// The read state of a chat in the list of chats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DialogRead {
    /// Id of the last message read.
    pub up_to: i32,
    pub unread: i64,
    /// The user marked the chat as unread.
    pub marked: bool,
}

impl DialogRead {
    pub(crate) fn of(dialog: &tl::enums::Dialog) -> Option<Self> {
        let tl::enums::Dialog::Dialog(d) = dialog else {
            return None;
        };
        Some(Self {
            // Own messages move the top, not always the place.
            up_to: if d.unread_count == 0 {
                d.read_inbox_max_id.max(d.top_message)
            } else {
                d.read_inbox_max_id
            },
            unread: i64::from(d.unread_count),
            marked: d.unread_mark,
        })
    }
}

pub(crate) fn apply_dialog(
    db: &Database,
    connection_id: &str,
    chat_id: &str,
    read: DialogRead,
) -> anyhow::Result<()> {
    read_up_to(db, connection_id, chat_id, read.up_to, read.unread)?;
    if read.marked && read.unread == 0 {
        apply_mark(db, connection_id, chat_id, true)?;
    }
    Ok(())
}

fn read_up_to(
    db: &Database,
    connection_id: &str,
    chat_id: &str,
    max_id: i32,
    unread: i64,
) -> anyhow::Result<()> {
    let place = ids::message_external_id(connection_id, chat_id, max_id);
    let place = ReadPlace {
        external_id: &place,
        timestamp: 0,
    };
    let conversation = ids::conversation_row_id(connection_id, chat_id);
    // The place never goes back in Telegram: an older one is an old event.
    let changed = db.follow_read_up_to(&conversation, place, None, unread)?;
    debug!(conversation, max_id, unread, changed, "telegram chat read");
    Ok(())
}

/// The mark shows on the chat, whose messages all stay read in Telegram. Here
/// it is on the last message received.
fn apply_mark(
    db: &Database,
    connection_id: &str,
    chat_id: &str,
    unread: bool,
) -> anyhow::Result<()> {
    let conversation = ids::conversation_row_id(connection_id, chat_id);
    let Some(newest) = db.newest_message(&conversation, true)? else {
        return Ok(());
    };
    if !unread {
        db.mark_read_up_to(&conversation, (&newest).into())?;
    } else if newest.is_read != Some(false) {
        db.mark_unread_from(&conversation, (&newest).into())?;
    }
    Ok(())
}

/// Apply a live update, if it is about what is read.
pub(crate) fn apply_update(
    db: &Database,
    connection_id: &str,
    update: &tl::enums::Update,
) -> anyhow::Result<()> {
    match update {
        tl::enums::Update::ReadHistoryInbox(u) if u.top_msg_id.is_none() => {
            let chat_id = PeerId::from(&u.peer).to_string();
            let unread = i64::from(u.still_unread_count);
            read_up_to(db, connection_id, &chat_id, u.max_id, unread)
        }
        tl::enums::Update::ReadChannelInbox(u) => {
            let chat_id = PeerId::channel_unchecked(u.channel_id).to_string();
            let unread = i64::from(u.still_unread_count);
            read_up_to(db, connection_id, &chat_id, u.max_id, unread)
        }
        tl::enums::Update::DialogUnreadMark(u) if u.saved_peer_id.is_none() => match &u.peer {
            tl::enums::DialogPeer::Peer(p) => {
                let chat_id = PeerId::from(&p.peer).to_string();
                apply_mark(db, connection_id, &chat_id, u.unread)
            }
            _ => Ok(()),
        },
        _ => Ok(()),
    }
}

/// Read up to a message. Telegram ignores a place older than its own.
pub(crate) async fn mark_read(client: &Client, peer: PeerRef, max_id: i32) -> anyhow::Result<()> {
    if peer.id.kind() == PeerKind::Channel {
        client
            .invoke(&tl::functions::channels::ReadHistory {
                channel: peer.into(),
                max_id,
            })
            .await?;
    } else {
        client
            .invoke(&tl::functions::messages::ReadHistory {
                peer: peer.into(),
                max_id,
            })
            .await?;
    }
    set_mark(client, peer, false).await
}

/// Show the chat as unread, or not.
pub(crate) async fn set_mark(client: &Client, peer: PeerRef, unread: bool) -> anyhow::Result<()> {
    client
        .invoke(&tl::functions::messages::MarkDialogUnread {
            unread,
            parent_peer: None,
            peer: tl::types::InputDialogPeer { peer: peer.into() }.into(),
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use void_core::models::ConversationKind;

    use super::super::sync::{build_void_message, live_conversation, TgMessageFields};
    use super::*;

    const CHAT: &str = "42";
    const CHANNEL: &str = "-1001234567890";

    fn receive(db: &Database, chat: &str, id: i32, outgoing: bool) {
        let conv = ids::conversation_row_id("tg", chat);
        let existing = db.get_conversation(&conv).unwrap();
        let kind = ConversationKind::Dm;
        let date = i64::from(id);
        let row = live_conversation(existing.as_ref(), "tg", chat, None, kind, date, false);
        db.upsert_conversation(&row).unwrap();
        let fields = TgMessageFields {
            id,
            date,
            outgoing,
            ..Default::default()
        };
        db.upsert_message(&build_void_message(&fields, "tg", chat, &conv))
            .unwrap();
    }

    fn unread(db: &Database, chat: &str) -> Option<i64> {
        let conv = ids::conversation_row_id("tg", chat);
        db.get_conversation(&conv).unwrap().unwrap().unread_count
    }

    fn read_chat(max_id: i32, still_unread_count: i32) -> tl::enums::Update {
        tl::types::UpdateReadHistoryInbox {
            folder_id: None,
            peer: tl::types::PeerUser { user_id: 42 }.into(),
            top_msg_id: None,
            max_id,
            still_unread_count,
            pts: 1,
            pts_count: 1,
        }
        .into()
    }

    #[test]
    fn reads_made_elsewhere_are_followed() {
        let db = Database::open_in_memory().unwrap();
        for id in 9..=11 {
            receive(&db, CHAT, id, false);
        }
        receive(&db, CHAT, 12, true);
        assert_eq!(
            unread(&db, CHAT),
            Some(3),
            "a reply reads nothing by itself"
        );
        apply_update(&db, "tg", &read_chat(10, 1)).unwrap();
        assert_eq!(unread(&db, CHAT), Some(1));
        // An old event.
        apply_update(&db, "tg", &read_chat(9, 2)).unwrap();
        assert_eq!(unread(&db, CHAT), Some(1));
        apply_update(&db, "tg", &read_chat(12, 0)).unwrap();
        assert_eq!(unread(&db, CHAT), Some(0));

        receive(&db, CHANNEL, 5, false);
        let update = tl::types::UpdateReadChannelInbox {
            folder_id: None,
            channel_id: 1234567890,
            max_id: 5,
            still_unread_count: 0,
            pts: 1,
        };
        apply_update(&db, "tg", &update.into()).unwrap();
        assert_eq!(unread(&db, CHANNEL), Some(0));
    }

    #[test]
    fn the_unread_mark_is_on_the_last_message() {
        let db = Database::open_in_memory().unwrap();
        receive(&db, CHAT, 1, false);
        receive(&db, CHAT, 2, false);
        let read = DialogRead {
            up_to: 2,
            unread: 0,
            marked: true,
        };
        apply_dialog(&db, "tg", CHAT, read).unwrap();
        assert_eq!(unread(&db, CHAT), Some(1));
        let mark = |unread: bool| {
            tl::types::UpdateDialogUnreadMark {
                unread,
                peer: tl::types::DialogPeer {
                    peer: tl::types::PeerUser { user_id: 42 }.into(),
                }
                .into(),
                saved_peer_id: None,
            }
            .into()
        };
        apply_update(&db, "tg", &mark(false)).unwrap();
        assert_eq!(unread(&db, CHAT), Some(0));
        apply_update(&db, "tg", &mark(true)).unwrap();
        assert_eq!(unread(&db, CHAT), Some(1));
    }

    #[test]
    fn more_unread_than_void_stored() {
        let db = Database::open_in_memory().unwrap();
        receive(&db, CHAT, 500, false);
        let read = DialogRead {
            up_to: 300,
            unread: 150,
            marked: false,
        };
        apply_dialog(&db, "tg", CHAT, read).unwrap();
        assert_eq!(unread(&db, CHAT), Some(150));
    }
}
