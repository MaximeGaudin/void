use std::sync::Arc;

use wa_rs::types::events::Event;
use wa_rs::types::message::MessageSource;
use wa_rs_proto::whatsapp::{Conversation, HistorySyncMsg, MessageKey, UserReceipt};

use super::super::events::EventSink;
use super::super::sync;
use super::super::tests::{live_info, text_msg};
use super::*;
use DeliveryStatus::*;

const GROUP: &str = "120363@g.us";
const BOB: &str = "33611111111@s.whatsapp.net";
const BOB_PHONE: &str = "33611111111:3@s.whatsapp.net";
const BOB_LID: &str = "777@lid";
const EVE: &str = "33699999999@s.whatsapp.net";
const ME: &str = "33600000000:7@s.whatsapp.net";
const MY_LID: &str = "94004066660357:2@lid";

fn identity() -> OwnIdentity {
    OwnIdentity {
        phone_jid: Some("33600000000@s.whatsapp.net".into()),
        lid_jid: Some("94004066660357@lid".into()),
    }
}

struct Live {
    db: Arc<Database>,
    sink: EventSink,
}

impl Live {
    fn new() -> Self {
        let db = Arc::new(Database::open_in_memory().unwrap());
        let sink = EventSink::new(
            "c",
            Some(Arc::clone(&db)),
            Arc::new(std::sync::Mutex::new(identity())),
            Default::default(),
            None,
        );
        Self { db, sink }
    }

    async fn message(&self, id: &str, chat: &str, sender: &str) {
        let info = live_info(id, chat, sender, sender == ME, "Name");
        let event = Event::Message(Box::new(text_msg("hello")), info);
        self.sink.store(&event, false).await;
    }

    async fn receipt(&self, id: &str, chat: &str, sender: &str, kind: &str) {
        let sender: Jid = sender.parse().unwrap();
        let event = Event::Receipt(Receipt {
            source: MessageSource {
                chat: chat.parse().unwrap(),
                sender: sender.clone(),
                ..Default::default()
            },
            message_ids: vec![id.into()],
            timestamp: chrono::Utc::now(),
            r#type: ReceiptType::from(kind.to_string()),
            message_sender: sender,
        });
        self.sink.store(&event, false).await;
    }

    fn delivery(&self, id: &str) -> Option<Delivery> {
        let message = self.db.find_message_by_external_id("c", id).unwrap();
        message.unwrap().delivery()
    }

    fn status(&self, id: &str) -> Option<DeliveryStatus> {
        self.delivery(id).map(|d| d.status)
    }

    fn readers(&self, id: &str) -> Vec<(String, Option<String>)> {
        let readers = self.delivery(id).unwrap().read_by.unwrap();
        readers.into_iter().map(|r| (r.id, r.name)).collect()
    }
}

#[tokio::test]
async fn a_message_from_the_phone_is_sent_delivered_then_read() {
    let live = Live::new();
    live.message("M", BOB, ME).await;
    assert_eq!(live.status("M"), Some(Sent));
    assert_eq!(live.delivery("M").unwrap().read_by, None);
    // wa-rs says "delivery" for a receipt without a type.
    live.receipt("M", BOB_PHONE, BOB_PHONE, "delivery").await;
    assert_eq!(live.status("M"), Some(Delivered));
    live.receipt("M", BOB, BOB, "read").await;
    assert_eq!(live.status("M"), Some(Read));
    live.receipt("M", BOB, BOB, "delivery").await;
    assert_eq!(live.status("M"), Some(Read));
}

#[tokio::test]
async fn a_message_sent_with_void_gets_its_receipts() {
    let live = Live::new();
    let message = text_msg("hello");
    let send = |id| sync::store_sent_message(&live.db, "c", &identity(), BOB, id, &message, 100);
    send("M1").unwrap();
    assert_eq!(live.status("M1"), Some(Sent));
    live.receipt("M1", BOB, BOB, "read").await;
    assert_eq!(live.status("M1"), Some(Read));
    // The receipt can be stored before the message.
    live.receipt("M2", BOB, BOB, "delivery").await;
    send("M2").unwrap();
    assert_eq!(live.status("M2"), Some(Delivered));
}

#[tokio::test]
async fn my_other_devices_and_other_kinds_say_nothing() {
    let live = Live::new();
    live.message("M", BOB, ME).await;
    live.message("G", GROUP, ME).await;
    for me in [ME, MY_LID] {
        for kind in ["delivery", "read", "played", "sender", "read-self"] {
            live.receipt("M", me, me, kind).await;
            live.receipt("G", GROUP, me, kind).await;
        }
    }
    for kind in ["inactive", "server-error", "read-self", "sender", "new"] {
        live.receipt("M", BOB, BOB, kind).await;
    }
    // No participant.
    live.receipt("G", GROUP, GROUP, "read").await;
    assert_eq!(live.status("M"), Some(Sent));
    assert_eq!(live.status("G"), Some(Sent));
}

#[tokio::test]
async fn a_group_lists_who_read() {
    let live = Live::new();
    live.message("B", GROUP, BOB).await;
    live.message("M", GROUP, ME).await;
    assert_eq!(live.readers("M"), []);
    live.receipt("M", GROUP, EVE, "delivery").await;
    assert_eq!(live.status("M"), Some(Delivered));
    live.receipt("M", GROUP, BOB_PHONE, "read").await;
    live.receipt("M", GROUP, EVE, "delivery").await;
    live.receipt("M", GROUP, EVE, "read").await;
    live.receipt("M", GROUP, BOB, "played").await;
    assert_eq!(live.status("M"), Some(Read));
    let listed = [
        (BOB.to_string(), Some("Name".to_string())),
        (EVE.to_string(), None),
    ];
    assert_eq!(live.readers("M"), listed);
    // The same person under their other id.
    jid_alias::remember(&live.db, "c", BOB, BOB_LID);
    live.receipt("M", GROUP, BOB_LID, "read").await;
    assert_eq!(live.readers("M"), listed);
    // The message of someone else, and a receipt from outside the group.
    live.receipt("B", GROUP, EVE, "read").await;
    assert_eq!(live.delivery("B"), None);
    live.message("M2", GROUP, ME).await;
    live.receipt("M2", BOB, BOB, "read").await;
    assert_eq!(live.status("M2"), Some(Sent));
}

#[tokio::test]
async fn reading_a_direct_chat_reads_what_was_delivered() {
    let live = Live::new();
    for id in ["M1", "M2", "M3"] {
        live.message(id, BOB, ME).await;
        live.receipt(id, BOB, BOB, "delivery").await;
    }
    live.message("E", EVE, ME).await;
    live.receipt("E", EVE, EVE, "delivery").await;
    live.receipt("M1", BOB, BOB, "read").await;
    for id in ["M1", "M2", "M3"] {
        assert_eq!(live.status(id), Some(Read), "{id}");
    }
    assert_eq!(live.status("E"), Some(Delivered));
}

#[tokio::test]
async fn a_lid_not_linked_to_the_chat_yet_is_accepted() {
    let live = Live::new();
    live.message("M", BOB, ME).await;
    live.receipt("M", BOB_LID, BOB_LID, "read").await;
    assert_eq!(live.status("M"), Some(Read));
}

#[test]
fn history_brings_the_status_and_does_not_take_it_back() {
    let db = Database::open_in_memory().unwrap();
    let store = |id: &str, chat: &str, status: Option<Status>, receipts: Vec<UserReceipt>| {
        let message = WebMessageInfo {
            key: MessageKey {
                id: Some(id.into()),
                from_me: Some(true),
                ..Default::default()
            },
            message: Some(text_msg("hello")),
            message_timestamp: Some(100),
            status: status.map(|s| s as i32),
            user_receipt: receipts,
            ..Default::default()
        };
        let page = Conversation {
            id: chat.into(),
            messages: vec![HistorySyncMsg {
                message: Some(message),
                ..Default::default()
            }],
            ..Default::default()
        };
        sync::store_conversation(&db, "c", &identity(), &page).unwrap();
        let message = db.find_message_by_external_id("c", id).unwrap();
        message.unwrap().delivery()
    };
    let is = |status, at| Some(Delivery::new(status, at));
    assert_eq!(store("M", BOB, None, vec![]), None);
    assert_eq!(store("M", BOB, Some(Status::Pending), vec![]), None);
    assert_eq!(
        store("M", BOB, Some(Status::ServerAck), vec![]),
        is(Sent, Some(100))
    );
    assert_eq!(store("M", BOB, Some(Status::Read), vec![]), is(Read, None));
    assert_eq!(
        store("M", BOB, Some(Status::DeliveryAck), vec![]),
        is(Read, None)
    );
    assert_eq!(
        store("F", BOB, Some(Status::Error), vec![]),
        is(Failed, None)
    );
    let receipt = |jid: &str, read| UserReceipt {
        user_jid: jid.into(),
        receipt_timestamp: Some(110),
        read_timestamp: read,
        ..Default::default()
    };
    let group = store(
        "G",
        GROUP,
        Some(Status::DeliveryAck),
        vec![
            receipt(ME, Some(101)),
            receipt(EVE, Some(130)),
            receipt(BOB, Some(120)),
            receipt("1@lid", None),
        ],
    )
    .unwrap();
    assert_eq!((group.status, group.at), (Read, Some(120)));
    let readers: Vec<_> = group.read_by.unwrap().into_iter().map(|r| r.id).collect();
    assert_eq!(readers, [BOB, EVE]);
}
