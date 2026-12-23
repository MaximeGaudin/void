use super::super::sync;
use super::super::tests::{live_info, text_msg};
use super::*;
use std::sync::Arc;
use void_core::models::Message;
use wa_rs::types::events::Event;
use wa_rs_proto::whatsapp::message::{
    DeviceSentMessage, FutureProofMessage, ImageMessage, ProtocolMessage,
};
use wa_rs_proto::whatsapp::{Conversation, HistorySyncMsg, MessageKey};

const GROUP: &str = "120363@g.us";
const BOB: &str = "33611111111@s.whatsapp.net";
const BOB_LID: &str = "777@lid";
const EVE: &str = "33699999999@s.whatsapp.net";
const ME: &str = "33600000000:7@s.whatsapp.net";

fn identity() -> OwnIdentity {
    OwnIdentity {
        phone_jid: Some("33600000000@s.whatsapp.net".into()),
        lid_jid: Some("94004066660357@lid".into()),
    }
}

fn sink() -> (Arc<Database>, super::super::events::EventSink) {
    let db = Arc::new(Database::open_in_memory().unwrap());
    let sink = super::super::events::EventSink::new(
        "c",
        Some(Arc::clone(&db)),
        Arc::new(std::sync::Mutex::new(identity())),
        Default::default(),
        None,
    );
    (db, sink)
}

fn protocol(kind: Option<i32>, id: &str, new: Option<WaMessage>) -> WaMessage {
    WaMessage {
        protocol_message: Some(Box::new(ProtocolMessage {
            key: Some(MessageKey {
                id: Some(id.into()),
                from_me: Some(true),
                ..Default::default()
            }),
            r#type: kind,
            edited_message: new.map(Box::new),
            ..Default::default()
        })),
        ..Default::default()
    }
}

fn revoke(id: &str) -> WaMessage {
    protocol(Some(Type::Revoke as i32), id, None)
}

/// The form WhatsApp uses: the protocol message inside an `edited_message`.
fn edit(id: &str, text: &str) -> WaMessage {
    wrap_edited(protocol(
        Some(Type::MessageEdit as i32),
        id,
        Some(text_msg(text)),
    ))
}

fn wrap_edited(inner: WaMessage) -> WaMessage {
    WaMessage {
        edited_message: Some(Box::new(FutureProofMessage {
            message: Some(Box::new(inner)),
        })),
        ..Default::default()
    }
}

fn from_phone(inner: WaMessage) -> WaMessage {
    WaMessage {
        device_sent_message: Some(Box::new(DeviceSentMessage {
            message: Some(Box::new(inner)),
            ..Default::default()
        })),
        ..Default::default()
    }
}

/// (stanza id, chat, sender)
type Stanza<'a> = (&'a str, &'a str, &'a str);

fn info((id, chat, sender): Stanza<'_>) -> MessageInfo {
    live_info(id, chat, sender, sender == ME, "Name")
}

fn get(db: &Database, id: &str) -> Message {
    db.find_message_by_external_id("c", id).unwrap().unwrap()
}

fn count(db: &Database) -> i64 {
    let page = db.recent_messages_paginated(None, None, 1, 0, true, true, false);
    page.unwrap().1
}

struct Live {
    db: Arc<Database>,
    sink: super::super::events::EventSink,
}

impl Live {
    fn new() -> Self {
        let (db, sink) = sink();
        Self { db, sink }
    }

    async fn receive(&self, stanza: Stanza<'_>, msg: WaMessage) {
        self.receive_as(info(stanza), msg, false).await;
    }

    async fn receive_as(&self, info: MessageInfo, msg: WaMessage, admin: bool) {
        let event = Event::Message(Box::new(msg), info);
        self.sink.store(&event, admin).await;
    }

    fn body(&self, id: &str) -> Option<String> {
        get(&self.db, id).body
    }
}

#[tokio::test]
async fn authors_edit_and_delete_in_direct_chats_and_groups() {
    for (chat, sender) in [(BOB, BOB), (GROUP, BOB), (BOB, ME), (GROUP, ME)] {
        let wrap = |msg| if sender == ME { from_phone(msg) } else { msg };
        let live = Live::new();
        live.receive(("M1", chat, sender), wrap(text_msg("v1")))
            .await;
        live.receive(("E1", chat, sender), wrap(edit("M1", "v2")))
            .await;
        let edited = get(&live.db, "M1");
        assert_eq!(edited.body.as_deref(), Some("v2"), "{chat} {sender}");
        assert!(edited.edited_at().is_some());
        // Not wrapped in an `edited_message`.
        let bare = protocol(Some(Type::MessageEdit as i32), "M1", Some(text_msg("v3")));
        live.receive(("E2", chat, sender), wrap(bare)).await;
        assert_eq!(live.body("M1").as_deref(), Some("v3"));

        live.receive(("D1", chat, sender), wrap(revoke("M1"))).await;
        let deleted = get(&live.db, "M1");
        assert!(deleted.is_deleted(), "{chat} {sender}");
        assert_eq!(deleted.body, None);
        // Delivered again: still deleted.
        live.receive(("M1", chat, sender), wrap(text_msg("v1")))
            .await;
        assert_eq!(live.body("M1"), None);
        assert_eq!(count(&live.db), 1, "no new row");
    }
}

#[tokio::test]
async fn nobody_changes_the_message_of_someone_else() {
    for author in [BOB, ME] {
        let live = Live::new();
        live.receive(("M1", GROUP, author), text_msg("v1")).await;
        live.receive(("E1", GROUP, EVE), edit("M1", "hacked")).await;
        live.receive(("D1", GROUP, EVE), revoke("M1")).await;
        // From a direct chat, even as "admin" of something else.
        live.receive_as(info(("D2", EVE, EVE)), revoke("M1"), true)
            .await;
        // With the id of the message itself.
        live.receive(("M1", GROUP, EVE), text_msg("hacked")).await;
        live.receive(("M1", GROUP, EVE), wrap_edited(text_msg("hacked")))
            .await;
        assert_eq!(live.body("M1").as_deref(), Some("v1"), "{author}");
        assert_eq!(get(&live.db, "M1").edited_at(), None);
    }
    // The contact of a direct chat does not change mine, nor I theirs.
    let live = Live::new();
    live.receive(("MINE", BOB, ME), text_msg("mine")).await;
    live.receive(("THEIRS", BOB, BOB), text_msg("theirs")).await;
    live.receive(("D1", BOB, BOB), revoke("MINE")).await;
    live.receive(("D2", BOB, ME), revoke("THEIRS")).await;
    assert_eq!(live.body("MINE").as_deref(), Some("mine"));
    assert_eq!(live.body("THEIRS").as_deref(), Some("theirs"));
}

#[tokio::test]
async fn an_admin_deletes_but_does_not_edit() {
    let live = Live::new();
    live.receive(("M1", GROUP, BOB), text_msg("spam")).await;
    let eve = |id| info((id, GROUP, EVE));
    let asks = |msg: &WaMessage, info: &MessageInfo| {
        needs_admin(&live.db, "c", &parse(msg, 1).unwrap(), info, &identity())
    };
    assert!(asks(&revoke("M1"), &eve("D1")));
    assert!(!asks(&edit("M1", "x"), &eve("D1")));
    assert!(!asks(&revoke("M1"), &info(("D1", GROUP, BOB))));
    assert!(!asks(&revoke("M1"), &info(("D1", GROUP, ME))));
    // Not stored yet: only its key says that it is someone else's.
    assert!(!asks(&revoke("LATER"), &eve("D1")));
    let mut named = revoke("LATER");
    let key = named.protocol_message.as_mut().unwrap().key.as_mut();
    key.unwrap().participant = Some(BOB.into());
    assert!(asks(&named, &eve("D1")));

    live.receive_as(eve("E1"), edit("M1", "x"), true).await;
    assert_eq!(live.body("M1").as_deref(), Some("spam"));
    live.receive_as(eve("D1"), revoke("M1"), true).await;
    assert!(get(&live.db, "M1").is_deleted());
    // Before the message: remembered as allowed.
    live.receive_as(eve("D2"), named, true).await;
    live.receive(("LATER", GROUP, BOB), text_msg("spam")).await;
    assert!(get(&live.db, "LATER").is_deleted());

    // I am the admin, from my phone.
    live.receive(("M2", GROUP, BOB), text_msg("spam")).await;
    live.receive(("D3", GROUP, ME), from_phone(revoke("M2")))
        .await;
    assert!(get(&live.db, "M2").is_deleted());
}

#[tokio::test]
async fn the_author_is_known_by_phone_number_and_lid() {
    // The stanza names both forms.
    let live = Live::new();
    live.receive(("M1", GROUP, BOB), text_msg("v1")).await;
    let mut both = info(("E1", GROUP, BOB_LID));
    live.receive_as(both.clone(), edit("M1", "v2"), false).await;
    assert_eq!(live.body("M1").as_deref(), Some("v1"), "a stranger so far");
    both.source.sender_alt = Some(BOB.parse().unwrap());
    live.receive_as(both, edit("M1", "v2"), false).await;
    assert_eq!(live.body("M1").as_deref(), Some("v2"));

    // Learnt earlier from a direct chat, and the chat itself changed form.
    jid_alias::remember(&live.db, "c", BOB, BOB_LID);
    live.receive(("M2", BOB, BOB), text_msg("v1")).await;
    live.receive(("E2", BOB_LID, BOB_LID), edit("M2", "v2"))
        .await;
    assert_eq!(live.body("M2").as_deref(), Some("v2"));
    live.receive(("D1", GROUP, BOB_LID), revoke("M1")).await;
    assert!(get(&live.db, "M1").is_deleted());

    // A message sent by void, changed on the phone.
    let sent = text_msg("v1");
    sync::store_sent_message(&live.db, "c", &identity(), BOB, "M3", &sent, 100).unwrap();
    live.receive(("D2", BOB, ME), from_phone(revoke("M3")))
        .await;
    assert!(get(&live.db, "M3").is_deleted());
}

#[tokio::test]
async fn a_change_before_its_message_is_applied_on_arrival() {
    let live = Live::new();
    live.receive(("E1", GROUP, BOB), edit("M1", "v2")).await;
    live.receive(("E2", GROUP, EVE), edit("M1", "hacked")).await;
    live.receive(("D1", BOB, BOB), revoke("M2")).await;
    assert_eq!(count(&live.db), 0);
    live.receive(("M1", GROUP, BOB), text_msg("v1")).await;
    live.receive(("M2", BOB, BOB), text_msg("oops")).await;
    assert_eq!(live.body("M1").as_deref(), Some("v2"));
    assert!(get(&live.db, "M1").edited_at().is_some());
    assert!(get(&live.db, "M2").is_deleted());
}

#[tokio::test]
async fn a_new_version_with_the_id_of_the_original_is_an_edit() {
    let live = Live::new();
    let photo = |caption: &str| WaMessage {
        image_message: Some(Box::new(ImageMessage {
            caption: Some(caption.into()),
            mimetype: Some("image/jpeg".into()),
            ..Default::default()
        })),
        ..Default::default()
    };
    live.receive(("M1", BOB, BOB), photo("v1")).await;
    live.receive(("M1", BOB, BOB), wrap_edited(text_msg("v2")))
        .await;
    let stored = get(&live.db, "M1");
    assert_eq!(stored.body.as_deref(), Some("v2"));
    assert!(stored.edited_at().is_some());
    assert_eq!(stored.media_type.as_deref(), Some("image"));
    assert_eq!(stored.metadata.unwrap()["mimetype"], "image/jpeg");

    live.receive(("M2", BOB, BOB), wrap_edited(text_msg("only version")))
        .await;
    assert!(get(&live.db, "M2").edited_at().is_some());
}

#[test]
fn other_protocol_messages_are_ignored() {
    // A missing type must not be read as REVOKE, whose number is 0.
    assert_eq!(parse(&protocol(None, "M1", None), 1), None);
    let ephemeral = Type::EphemeralSetting as i32;
    assert_eq!(parse(&protocol(Some(ephemeral), "M1", None), 1), None);
    let edit_of_nothing = protocol(Some(Type::MessageEdit as i32), "M1", None);
    assert_eq!(parse(&edit_of_nothing, 1), None);
    assert_eq!(parse(&revoke(""), 1), None);
    assert_eq!(parse(&text_msg("hello"), 1), None);
}

fn history_msg(
    id: &str,
    participant: Option<&str>,
    ts: u64,
    msg: Option<WaMessage>,
) -> WebMessageInfo {
    WebMessageInfo {
        key: MessageKey {
            id: Some(id.into()),
            from_me: Some(false),
            participant: participant.map(Into::into),
            ..Default::default()
        },
        message: msg,
        message_timestamp: Some(ts),
        ..Default::default()
    }
}

#[test]
fn history_applies_changes_and_does_not_bring_back_the_old_text() {
    let db = Database::open_in_memory().unwrap();
    let store = |messages: Vec<WebMessageInfo>| {
        let conv = Conversation {
            id: GROUP.into(),
            messages: messages
                .into_iter()
                .map(|m| HistorySyncMsg {
                    message: Some(m),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        sync::store_conversation(&db, "c", &identity(), &conv).unwrap();
    };
    let original = || {
        ["M1", "M2", "M3", "M4"]
            .map(|id| history_msg(id, Some(BOB), 100, Some(text_msg("v1"))))
            .to_vec()
    };
    let mut page = vec![
        history_msg("E1", Some(BOB), 50, Some(edit("M1", "v2"))),
        history_msg("D1", Some(BOB), 200, Some(revoke("M2"))),
        history_msg("D2", Some(EVE), 200, Some(revoke("M3"))),
    ];
    page.extend(original());
    store(page);
    let state = |id| {
        let msg = get(&db, id);
        (msg.body.clone(), msg.edited_at(), msg.deleted_at())
    };
    assert_eq!(state("M1"), (Some("v2".into()), Some(50), None));
    assert_eq!(state("M2"), (None, None, Some(200)));
    assert_eq!(state("M3"), (Some("v1".into()), None, None));

    // Deleted since: the phone keeps an empty message.
    let mut stub = history_msg("M4", Some(BOB), 100, None);
    stub.message_stub_type = Some(StubType::AdminRevoke as i32);
    store(vec![stub]);
    assert!(get(&db, "M4").is_deleted());

    store(original());
    assert_eq!(state("M1").0.as_deref(), Some("v2"));
    assert_eq!(state("M2").0, None);
    assert_eq!(state("M4").0, None);
}

#[tokio::test(start_paused = true)]
async fn admins_are_asked_for_once_and_a_failure_is_a_no() {
    let admins = GroupAdmins::default();
    let asked = std::sync::atomic::AtomicUsize::new(0);
    let check = |sender: &str, answer: anyhow::Result<Vec<String>>| {
        let sender = vec![sender.to_string()];
        let (admins, asked) = (&admins, &asked);
        async move {
            admins
                .check(GROUP, &sender, || async {
                    asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    answer
                })
                .await
        }
    };
    assert!(!check(BOB, Err(anyhow::anyhow!("offline"))).await);
    assert!(
        !check(BOB, Ok(vec![BOB.into()])).await,
        "not asked again yet"
    );
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);
    tokio::time::advance(MIN_QUERY_INTERVAL).await;
    assert!(check(BOB, Ok(vec![BOB.into()])).await);
    tokio::time::advance(MIN_QUERY_INTERVAL).await;
    assert!(check(BOB, Ok(vec![])).await, "still known");
    assert!(!check(EVE, Ok(vec![BOB.into()])).await);
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 3);
}

/// R3-CH-8: WhatsApp names the chat of my notes by my LID or by my number.
#[tokio::test]
async fn a_note_to_self_is_deleted_under_either_name_of_the_chat() {
    let me = identity();
    let (lid, phone) = (me.lid_jid.unwrap(), me.phone_jid.unwrap());
    for (written, deleted) in [(&lid, &phone), (&phone, &lid)] {
        let live = Live::new();
        live.receive(("N1", written, ME), from_phone(text_msg("note")))
            .await;
        let conversation = get(&live.db, "N1").conversation_id;
        assert_eq!(conversation, format!("wa_c_{lid}"));
        live.receive(("D1", deleted, ME), from_phone(revoke("N1")))
            .await;
        assert!(get(&live.db, "N1").is_deleted(), "{written} {deleted}");
    }
}
