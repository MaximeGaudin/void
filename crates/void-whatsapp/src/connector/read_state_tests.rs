use std::sync::Arc;

use wa_rs::types::events::{Event, OfflineSyncCompleted};
use wa_rs::types::message::MessageSource;
use wa_rs_binary::node::NodeContent;
use wa_rs_proto::whatsapp::sync_action_value::{MarkChatAsReadAction, SyncActionMessageRange};

use super::super::events::EventSink;
use super::super::self_chat::OwnIdentity;
use super::super::sync;
use super::super::tests::{live_info, text_msg};
use super::*;

const BOB: &str = "33611111111@s.whatsapp.net";
const EVE: &str = "777@lid";
const GROUP: &str = "120363@g.us";

fn request(messages: &[(&str, &str)]) -> ReadRequest {
    ReadRequest {
        messages: messages
            .iter()
            .map(|(id, sender)| ReadMessage {
                external_id: id.to_string(),
                sender: sender.to_string(),
            })
            .collect(),
        ..Default::default()
    }
}

fn attr(node: &Node, key: &str) -> Option<String> {
    let mut attrs = node.attrs();
    attrs.optional_string(key).map(|s| s.to_string())
}

/// The ids of a receipt, the first one and those of its list.
fn ids(node: &Node) -> Vec<String> {
    let mut ids = vec![attr(node, "id").unwrap()];
    if let Some(NodeContent::Nodes(lists)) = &node.content {
        assert_eq!(lists[0].tag, "list");
        if let Some(NodeContent::Nodes(items)) = &lists[0].content {
            ids.extend(items.iter().map(|i| attr(i, "id").unwrap()));
        }
    }
    ids
}

#[test]
fn the_blue_tick_follows_the_setting_of_the_account() {
    assert_eq!(tick_for(Some(&PrivacyValue::All)), (Tick::Blue, None));
    assert_eq!(tick_for(Some(&PrivacyValue::None)), (Tick::Own, None));
    // Not known: none is sent, and the user is told.
    for setting in [None, Some(PrivacyValue::Other("new".into()))] {
        let (tick, warning) = tick_for(setting.as_ref());
        assert_eq!(tick, Tick::Own);
        assert!(warning.unwrap().contains("no blue tick"));
    }
    let to = parse_jid(BOB).unwrap();
    for (tick, sent) in [(Tick::Blue, "read"), (Tick::Own, "read-self")] {
        let nodes = receipts(&request(&[("A", BOB)]), &to, tick, 1).unwrap();
        assert_eq!(attr(&nodes[0], "type").as_deref(), Some(sent));
    }
}

#[test]
fn a_direct_chat_gets_one_receipt_and_a_group_one_per_author() {
    let to = parse_jid(BOB).unwrap();
    let all = request(&[("A", BOB), ("B", BOB), ("C", BOB)]);
    let nodes = receipts(&all, &to, Tick::Blue, 42).unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].tag, "receipt");
    assert_eq!(attr(&nodes[0], "to").as_deref(), Some(BOB));
    assert_eq!(attr(&nodes[0], "t").as_deref(), Some("42"));
    assert_eq!(attr(&nodes[0], "participant"), None);
    assert_eq!(ids(&nodes[0]), ["A", "B", "C"]);

    let to = parse_jid(GROUP).unwrap();
    // A message whose author is not known does not hold the others back.
    let all = request(&[("A", BOB), ("B", EVE), ("C", BOB), ("D", GROUP)]);
    let nodes = receipts(&all, &to, Tick::Blue, 42).unwrap();
    let sent: Vec<_> = nodes
        .iter()
        .map(|n| (attr(n, "participant").unwrap(), ids(n)))
        .collect();
    assert_eq!(
        sent,
        [
            (BOB.to_string(), vec!["A".to_string(), "C".to_string()]),
            (EVE.to_string(), vec!["B".to_string()])
        ]
    );
    assert!(receipts(&request(&[("D", GROUP)]), &to, Tick::Blue, 1).is_err());
    let status = parse_jid("status@broadcast").unwrap();
    assert!(receipts(&request(&[("A", BOB)]), &status, Tick::Blue, 1).is_err());
}

fn sink() -> (Arc<Database>, EventSink) {
    let db = Arc::new(Database::open_in_memory().unwrap());
    let store = Some(Arc::clone(&db));
    let sink = EventSink::new("c", store, Default::default(), Default::default(), None);
    (db, sink)
}

fn receive(db: &Database, id: &str, ts: i64) {
    let mut info = live_info(id, BOB, BOB, false, "Bob");
    info.timestamp = chrono::DateTime::from_timestamp(ts, 0).unwrap();
    sync::handle_message(db, "c", &text_msg(id), &info, &OwnIdentity::default()).unwrap();
}

fn count(db: &Database) -> Option<i64> {
    let conversation = db.get_conversation(&format!("wa_c_{BOB}")).unwrap();
    conversation.unwrap().unread_count
}

fn receipt(id: &str, kind: ReceiptType) -> Event {
    let jid = parse_jid(BOB).unwrap();
    Event::Receipt(Receipt {
        source: MessageSource {
            chat: jid.clone(),
            sender: jid.clone(),
            ..Default::default()
        },
        message_ids: vec![id.into()],
        timestamp: chrono::Utc::now(),
        r#type: kind,
        message_sender: jid,
    })
}

#[tokio::test]
async fn opening_the_chat_on_the_phone_brings_the_count_to_zero() {
    let (db, sink) = sink();
    let now = chrono::Utc::now().timestamp();
    for (id, age) in [("A", 300), ("B", 200), ("C", 100)] {
        receive(&db, id, now - age);
    }
    assert_eq!(count(&db), Some(3));

    // Receipts of others say nothing of what the user read.
    for kind in [ReceiptType::Read, ReceiptType::Delivered] {
        sink.store(&receipt("C", kind), false).await;
    }
    assert_eq!(count(&db), Some(3));

    // One that waited for void to connect: only up to its message.
    sink.store(&receipt("A", ReceiptType::ReadSelf), false)
        .await;
    assert_eq!(count(&db), Some(2));

    let done = Event::OfflineSyncCompleted(OfflineSyncCompleted { count: 1 });
    sink.store(&done, false).await;
    receive(&db, "D", now);
    sink.store(&receipt("B", ReceiptType::ReadSelf), false)
        .await;
    assert_eq!(count(&db), Some(1), "D may have come after the reading");
    sink.store(&receipt("D", ReceiptType::ReadSelf), false)
        .await;
    assert_eq!(count(&db), Some(0));

    // An old receipt again changes nothing.
    sink.store(&receipt("A", ReceiptType::ReadSelf), false)
        .await;
    assert_eq!(count(&db), Some(0));
}

/// With read receipts on, the phone's own receipt has the type of the others:
/// it comes from the user's address, in a chat and in a group.
#[tokio::test]
async fn the_phones_blue_tick_counts_as_read() {
    let db = Arc::new(Database::open_in_memory().unwrap());
    let own = OwnIdentity {
        phone_jid: Some("33600000000@s.whatsapp.net".into()),
        lid_jid: Some("94004066660357@lid".into()),
    };
    let sink = EventSink::new(
        "c",
        Some(Arc::clone(&db)),
        Arc::new(std::sync::Mutex::new(own)),
        Default::default(),
        None,
    );
    for (n, device) in ["33600000000@s.whatsapp.net", "94004066660357:0@lid"]
        .into_iter()
        .enumerate()
    {
        let id = format!("A{n}");
        receive(&db, &id, 100 + n as i64);
        assert_eq!(count(&db), Some(1));
        let Event::Receipt(mut receipt) = receipt(&id, ReceiptType::Read) else {
            unreachable!()
        };
        receipt.source.sender = device.parse().unwrap();
        receipt.source.chat = receipt.source.sender.clone();
        sink.store(&Event::Receipt(receipt), false).await;
        assert_eq!(count(&db), Some(0), "{device}");
    }
}

fn mark(read: bool, up_to: i64) -> Event {
    Event::MarkChatAsReadUpdate(MarkChatAsReadUpdate {
        jid: parse_jid(BOB).unwrap(),
        timestamp: chrono::Utc::now(),
        action: Box::new(MarkChatAsReadAction {
            read: Some(read),
            message_range: Some(SyncActionMessageRange {
                last_message_timestamp: Some(up_to),
                ..Default::default()
            }),
        }),
        from_full_sync: false,
    })
}

#[tokio::test]
async fn a_chat_marked_read_or_unread_on_the_phone() {
    let (db, sink) = sink();
    receive(&db, "A", 100);
    receive(&db, "B", 200);
    sink.store(&mark(true, 100), false).await;
    assert_eq!(count(&db), Some(1));
    sink.store(&mark(true, 200), false).await;
    assert_eq!(count(&db), Some(0));
    // An old mark that comes late.
    sink.store(&mark(false, 100), false).await;
    assert_eq!(count(&db), Some(0));
    sink.store(&mark(false, 200), false).await;
    assert_eq!(count(&db), Some(1));
}

/// What void stores itself, and what it lists, sends no receipt: the only way
/// to one is `Connector::mark_read`.
#[tokio::test]
async fn nothing_to_mark_makes_no_request() {
    let connector = super::super::WhatsAppConnector::new("c", "/nonexistent/void-test.db");
    // It would fail: there is no connection.
    let nothing = connector.mark_read_via_sync(&request(&[])).await;
    assert_eq!(nothing.unwrap(), None);
    assert!(connector
        .mark_read_via_sync(&request(&[("A", BOB)]))
        .await
        .is_err());
}

fn history(ids: &[(&str, u64)], unread_count: Option<u32>) -> wa_rs_proto::whatsapp::Conversation {
    use wa_rs_proto::whatsapp::{HistorySyncMsg, MessageKey, WebMessageInfo};
    let message = |(id, ts): &(&str, u64)| HistorySyncMsg {
        message: Some(WebMessageInfo {
            key: MessageKey {
                id: Some(id.to_string()),
                from_me: Some(false),
                ..Default::default()
            },
            message: Some(text_msg(id)),
            message_timestamp: Some(*ts),
            ..Default::default()
        }),
        ..Default::default()
    };
    wa_rs_proto::whatsapp::Conversation {
        id: BOB.into(),
        unread_count,
        messages: ids.iter().map(message).collect(),
        ..Default::default()
    }
}

#[test]
fn the_history_tells_what_is_unread_until_something_is_read() {
    let db = Database::open_in_memory().unwrap();
    let me = OwnIdentity::default();
    let store = |conv| sync::store_conversation(&db, "c", &me, &conv).unwrap();
    let is_read = |id: &str| {
        let stored = db.find_message_by_external_id("c", id).unwrap();
        stored.unwrap().is_read
    };

    // No count: void does not know.
    store(history(&[("A", 10)], None));
    assert_eq!((count(&db), is_read("A")), (None, None));

    store(history(&[("B", 20), ("C", 30)], Some(1)));
    assert_eq!(count(&db), Some(1));
    assert_eq!(is_read("A"), Some(true));
    assert_eq!(is_read("B"), Some(true));
    assert_eq!(is_read("C"), Some(false));

    // Older messages, and an older count, come after the user read the chat.
    let c = db.find_message_by_external_id("c", "C").unwrap().unwrap();
    db.mark_read_up_to(&c.conversation_id, ReadPlace::from(&c))
        .unwrap();
    store(history(&[("0", 5), ("C", 30)], Some(1)));
    assert_eq!(count(&db), Some(0));
    assert_eq!(is_read("0"), Some(true));
}
