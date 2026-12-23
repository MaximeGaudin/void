use super::super::sync;
use super::super::tests::{live_info, text_msg};
use super::*;
use std::sync::Arc;
use void_core::mentions::Mention;
use void_core::models::Message;
use wa_rs::types::events::Event;
use wa_rs_proto::whatsapp::message::protocol_message::Type;
use wa_rs_proto::whatsapp::message::{ExtendedTextMessage, FutureProofMessage, ProtocolMessage};
use wa_rs_proto::whatsapp::MessageKey;

const GROUP: &str = "120363@g.us";
const BOB: &str = "33611111111@s.whatsapp.net";
const BOB_LID: &str = "777@lid";
const EVE: &str = "33699999999@s.whatsapp.net";
const ME: &str = "33600000000@s.whatsapp.net";
const MY_LID: &str = "94004066660357@lid";

fn me() -> OwnIdentity {
    OwnIdentity {
        phone_jid: Some(ME.into()),
        lid_jid: Some(MY_LID.into()),
    }
}

fn text(body: &str, jids: &[&str]) -> WaMessage {
    WaMessage {
        extended_text_message: Some(Box::new(ExtendedTextMessage {
            text: Some(body.into()),
            context_info: Some(Box::new(ContextInfo {
                mentioned_jid: jids.iter().map(|j| j.to_string()).collect(),
                ..Default::default()
            })),
            ..Default::default()
        })),
        ..Default::default()
    }
}

fn edit(id: &str, new: WaMessage) -> WaMessage {
    WaMessage {
        edited_message: Some(Box::new(FutureProofMessage {
            message: Some(Box::new(WaMessage {
                protocol_message: Some(Box::new(ProtocolMessage {
                    key: Some(MessageKey {
                        id: Some(id.into()),
                        ..Default::default()
                    }),
                    r#type: Some(Type::MessageEdit as i32),
                    edited_message: Some(Box::new(new)),
                    ..Default::default()
                })),
                ..Default::default()
            })),
        })),
        ..Default::default()
    }
}

struct Live {
    db: Arc<Database>,
    sink: super::super::events::EventSink,
}

impl Live {
    fn new() -> Self {
        let db = Arc::new(Database::open_in_memory().unwrap());
        me().save(&db, "c");
        jid_alias::remember(&db, "c", BOB, BOB_LID);
        let sink = super::super::events::EventSink::new(
            "c",
            Some(Arc::clone(&db)),
            Arc::new(std::sync::Mutex::new(me())),
            Default::default(),
            None,
        );
        Self { db, sink }
    }

    async fn receive(&self, id: &str, sender: &str, name: &str, msg: WaMessage) {
        let info = live_info(id, GROUP, sender, false, name);
        let event = Event::Message(Box::new(msg), info);
        self.sink.store(&event, false).await;
    }

    fn get(&self, id: &str, resolve: bool) -> Message {
        let msg = self.db.find_message_by_external_id("c", id).unwrap();
        let mut msgs = [msg.unwrap()];
        self.db.fill_mentions(&mut msgs, resolve).unwrap();
        let [msg] = msgs;
        msg
    }

    fn mentions(&self, id: &str) -> Vec<Mention> {
        self.get(id, false).mentions.unwrap()
    }
}

#[tokio::test]
async fn mentions_are_read_with_their_names() {
    let live = Live::new();
    live.receive("M1", BOB, "Bob", text_msg("hello")).await;
    live.receive(
        "M2",
        EVE,
        "Eve",
        text("@777 and @94004066660357, look", &[BOB_LID, MY_LID]),
    )
    .await;
    let found = live.mentions("M2");
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].raw.as_deref(), Some("@777"));
    assert_eq!(found[0].id, BOB_LID);
    // Bob wrote from his phone number, the group mentions his LID.
    assert_eq!(found[0].name.as_deref(), Some("Bob"));
    assert_eq!(found[0].is_me, Some(false));
    assert_eq!(found[1].is_me, Some(true));
    let resolved = live.get("M2", true);
    assert!(resolved.body.unwrap().starts_with("@Bob and @"));

    // The text can hold the other address, or nothing at all.
    live.receive("M3", EVE, "Eve", text("@33611111111 hi", &[BOB_LID]))
        .await;
    assert_eq!(live.mentions("M3")[0].raw.as_deref(), Some("@33611111111"));
    live.receive("M4", EVE, "Eve", text("hi all", &[ME])).await;
    assert_eq!(live.mentions("M4")[0].raw, None);
    assert_eq!(live.get("M4", false).mentions_me(), Some(true));
    // A number typed by hand mentions nobody.
    live.receive("M5", EVE, "Eve", text_msg("@33611111111"))
        .await;
    assert!(live.mentions("M5").is_empty());
}

#[tokio::test]
async fn an_edit_replaces_the_mentions() {
    let live = Live::new();
    live.receive("M1", EVE, "Eve", text("@777", &[BOB_LID]))
        .await;
    live.receive(
        "X1",
        EVE,
        "Eve",
        edit("M1", text("@94004066660357", &[MY_LID])),
    )
    .await;
    let found = live.mentions("M1");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].is_me, Some(true));
    live.receive("X2", EVE, "Eve", edit("M1", text_msg("never mind")))
        .await;
    assert!(live.mentions("M1").is_empty());
}

#[test]
fn a_mention_of_everyone_and_a_long_list() {
    let mut msg = text("@all hi", &[]);
    let info = msg.extended_text_message.as_mut().unwrap();
    info.context_info.as_mut().unwrap().non_jid_mentions = Some(1);
    let found = said(&msg, "@all hi");
    assert_eq!(
        found,
        [Mentioned::everyone(Some("@all".into()), "everyone")]
    );

    let db = Database::open_in_memory().unwrap();
    me().save(&db, "c");
    let mut jids: Vec<String> = (0..500).map(|n| format!("{}@lid", 1000 + n)).collect();
    jids.push(MY_LID.into());
    let jids: Vec<&str> = jids.iter().map(String::as_str).collect();
    let found = read(&db, "c", &text("@1300", &jids), "@1300");
    assert_eq!(found.len(), MAX_MENTIONS);
    assert_eq!(found[0].id, MY_LID);
    assert_eq!(found[1].raw.as_deref(), Some("@1300"));
}

/// What is sent: the text and the JIDs WhatsApp notifies.
#[test]
fn a_mention_is_sent_in_the_text_and_in_the_jids() {
    let bob = ("+33 6 11 11 11 11".to_string(), parse_jid(BOB_LID).unwrap());
    let content = MessageContent::from_text("hi @{+33 6 11 11 11 11}!");
    let (content, jids) = render(content, std::slice::from_ref(&bob));
    let context = notifying(None, jids);
    let msg = super::super::send::build_wa_message(&content, context).unwrap();
    let sent = msg.extended_text_message.as_ref().unwrap();
    assert_eq!(sent.text.as_deref(), Some("hi @777!"));
    assert_eq!(
        sent.context_info.as_ref().unwrap().mentioned_jid,
        [BOB_LID.to_string()]
    );

    // It is stored with its mention.
    let db = Database::open_in_memory().unwrap();
    sync::store_sent_message(&db, "c", &me(), GROUP, "S1", &msg, 10).unwrap();
    let mut msgs = [db.find_message_by_external_id("c", "S1").unwrap().unwrap()];
    db.fill_mentions(&mut msgs, false).unwrap();
    let mentions = msgs[0].mentions.as_ref().unwrap();
    assert_eq!(mentions[0].raw.as_deref(), Some("@777"));

    let photo = MessageContent::File {
        path: "a.jpg".into(),
        caption: None,
        mime_type: None,
        subject: None,
        append_signature: false,
        signature_from: None,
        cc: None,
        bcc: None,
        more_files: Vec::new(),
    };
    let MessageContent::File { caption, .. } = render(photo, &[bob]).0 else {
        panic!("a file stays a file");
    };
    assert_eq!(caption.as_deref(), Some("@777"));
}

#[test]
fn only_people_can_be_mentioned_and_not_in_a_document() {
    let hi = MessageContent::from_text("hi");
    check_mentions(&hi, &["+33 6 11 11 11 11".into(), BOB_LID.into()]).unwrap();
    for id in [GROUP, "all", "#Family"] {
        assert!(check_mentions(&hi, &[id.into()]).is_err(), "{id}");
    }
    let file = |path: &str| MessageContent::File {
        path: path.into(),
        caption: Some("hi".into()),
        mime_type: None,
        subject: None,
        append_signature: false,
        signature_from: None,
        cc: None,
        bcc: None,
        more_files: Vec::new(),
    };
    check_mentions(&file("/x/a.jpg"), &[BOB.into()]).unwrap();
    let err = check_mentions(&file("/x/a.pdf"), &[BOB.into()]).unwrap_err();
    assert!(err.to_string().contains("no caption"), "{err}");
}

#[test]
fn members_are_the_people_of_the_group() {
    let db = Database::open_in_memory().unwrap();
    me().save(&db, "c");
    let people = vec![
        (BOB_LID.to_string(), Some(BOB.to_string())),
        ("555@lid".to_string(), None),
        (MY_LID.to_string(), Some(ME.to_string())),
    ];
    let members = group_members(Some(&db), "c", &me(), people);
    let is_me: Vec<_> = members.iter().map(|m| m.is_me).collect();
    assert_eq!(is_me, [Some(false), Some(false), Some(true)]);
    // The pair is learnt: Bob's name can come from his direct chat.
    assert_eq!(jid_alias::lookup(&db, "c", BOB_LID).as_deref(), Some(BOB));

    let direct = members_of_direct_chat(&me(), "c", &parse_jid(BOB).unwrap()).unwrap();
    assert_eq!(direct.len(), 2);
    assert_eq!(direct[1].is_me, Some(true));
    assert!(members_of_direct_chat(&me(), "c", &parse_jid("1@newsletter").unwrap()).is_err());
}
