//! A message of the user never asks for their attention.

use super::fixtures::*;
use super::*;
use crate::models::{Conversation, ConversationKind, Identity, Message};
use crate::remote_changes::{ChangeKind, NewChange};

const CONN: &str = "conn";

fn db() -> Database {
    let db = test_db();
    db.upsert_conversation(&Conversation {
        metadata: Some(serde_json::json!({"slack": {"id": "C", "user": "UBOB"}})),
        ..make_conversation("c", CONN, "C")
    })
    .unwrap();
    db.record_identity(CONN, "slack", &Identity::new(["UME".to_string()]))
        .unwrap();
    db
}

fn message(id: &str, at: i64, context: Option<&str>, mine: Option<bool>) -> Message {
    Message {
        context_id: context.map(Into::into),
        is_from_me: mine,
        ..make_message(id, "c", CONN, id, at)
    }
}

fn archived(db: &Database, id: &str) -> bool {
    db.get_message_exact(id).unwrap().unwrap().is_archived
}

fn queue_archive(db: &Database) {
    let archive = NewChange {
        conversation_id: "c".into(),
        connection_id: CONN.into(),
        external_id: "C".into(),
        kind: ChangeKind::Archive,
        data: None,
        archived_up_to: 100,
        from_inbox: true,
        reaction: None,
    };
    db.request_change(&archive, Some(i64::MAX), 0).unwrap();
}

#[test]
fn an_own_message_leaves_an_archived_conversation_archived() {
    for context in [Some("t"), None] {
        let db = db();
        let theirs = message("theirs", 100, context, Some(false));
        db.upsert_message(&theirs).unwrap();
        db.archive_until(&theirs, 100, 5_000).unwrap();
        queue_archive(&db);

        assert!(db
            .upsert_message(&message("mine", 200, context, Some(true)))
            .unwrap());
        assert!(archived(&db, "mine") && archived(&db, "theirs"));
        assert!(db.snoozes_to_wake(300).unwrap().is_empty());
        assert!(db.remote_change("c").unwrap().is_some());

        // Void does not know who sent this one.
        db.upsert_message(&message("unknown", 300, context, None))
            .unwrap();
        assert!(!archived(&db, "unknown"));
        assert!(db.remote_change("c").unwrap().is_none());
    }
}

#[test]
fn an_own_message_known_by_its_sender_or_metadata_is_archived() {
    let db = db();
    let mut by_sender = message("sender", 100, None, None);
    by_sender.sender = "UME".into();
    let mut by_metadata = message("metadata", 100, None, None);
    by_metadata.metadata = Some(serde_json::json!({ "is_from_me": true }));
    db.upsert_messages(&[by_sender, by_metadata]).unwrap();
    assert!(archived(&db, "sender") && archived(&db, "metadata"));
}

#[test]
fn an_own_message_stays_with_the_one_it_answers() {
    let db = db();
    db.upsert_messages(&[
        message("theirs", 100, Some("t"), Some(false)),
        message("mine", 200, Some("t"), Some(true)),
        message("elsewhere", 300, Some("other"), Some(true)),
    ])
    .unwrap();
    assert!(!archived(&db, "mine"));
    assert!(archived(&db, "elsewhere"), "another thread");

    db.mark_message_archived_with_context("theirs").unwrap();
    assert!(archived(&db, "mine"));
}

#[test]
fn a_note_to_self_arrives_in_the_inbox() {
    let slack = |user: &str| Some(serde_json::json!({"slack": {"id": "D1", "user": user}}));
    for (connector, me, chat, metadata, kind, to_self) in [
        (
            "slack",
            "UME",
            "D1",
            slack("UME"),
            ConversationKind::Dm,
            true,
        ),
        (
            "slack",
            "UME",
            "D1",
            slack("U2"),
            ConversationKind::Dm,
            false,
        ),
        (
            "telegram",
            "42",
            "telegram_conn_42",
            None,
            ConversationKind::Dm,
            true,
        ),
        (
            "telegram",
            "42",
            "telegram_conn_43",
            None,
            ConversationKind::Dm,
            false,
        ),
        (
            "whatsapp",
            "33600@s.whatsapp.net",
            "33600@s.whatsapp.net",
            None,
            ConversationKind::Dm,
            true,
        ),
        (
            "whatsapp",
            "33600@s.whatsapp.net",
            "940@lid",
            None,
            ConversationKind::SelfChat,
            true,
        ),
        (
            "whatsapp",
            "33600@s.whatsapp.net",
            "33611@s.whatsapp.net",
            None,
            ConversationKind::Dm,
            false,
        ),
    ] {
        let case = format!("{connector} {chat} {metadata:?}");
        let db = test_db();
        db.upsert_conversation(&Conversation {
            connector: connector.into(),
            metadata,
            kind,
            ..make_conversation("c", CONN, chat)
        })
        .unwrap();
        let me = Identity::new([me.to_string()]);
        db.record_identity(CONN, connector, &me).unwrap();
        let mut note = message("note", 100, Some("t"), Some(true));
        note.connector = connector.into();
        db.upsert_message(&note).unwrap();
        assert_eq!(archived(&db, "note"), !to_self, "{case}");

        // Nor does the first start archive those stored before.
        let old = "UPDATE messages SET is_archived = 0";
        db.conn().unwrap().execute(old, []).unwrap();
        db.learn_identity(CONN, connector, &me).unwrap();
        assert_eq!(archived(&db, "note"), !to_self, "{case}");
    }
}

#[test]
fn gmail_decides_of_its_own_inbox() {
    let db = db();
    let mut to_myself = message("mail", 100, Some("t"), Some(true));
    to_myself.connector = "gmail".into();
    db.upsert_message(&to_myself).unwrap();
    assert!(!archived(&db, "mail"));
    assert_eq!(db.file_own_messages(CONN).unwrap(), 0);
}

#[test]
fn own_messages_left_alone_in_the_inbox_are_archived_once() {
    let db = db();
    db.upsert_messages(&[
        message("alone", 100, Some("a"), Some(true)),
        message("no-context", 100, None, Some(true)),
        message("theirs", 100, Some("b"), Some(false)),
        message("answer", 200, Some("b"), Some(true)),
        message("unknown", 100, Some("c"), None),
        message("wanted", 100, Some("d"), Some(false)),
        message("wanted-answer", 200, Some("d"), Some(true)),
    ])
    .unwrap();
    // The user put their own message back, and not the one it answers.
    db.mark_message_archived_with_context("wanted-answer")
        .unwrap();
    db.unarchive_message_with_context("wanted-answer").unwrap();
    db.mark_message_archived("wanted").unwrap();
    // As earlier versions stored them.
    let old = "UPDATE messages SET is_archived = 0 WHERE id IN ('alone', 'no-context')";
    db.conn().unwrap().execute(old, []).unwrap();

    assert_eq!(db.file_own_messages("other").unwrap(), 0);
    assert_eq!(db.file_own_messages(CONN).unwrap(), 2);
    assert!(archived(&db, "alone") && archived(&db, "no-context"));
    for id in ["theirs", "answer", "unknown", "wanted-answer"] {
        assert!(!archived(&db, id), "{id}");
    }

    db.conn().unwrap().execute(old, []).unwrap();
    assert_eq!(db.file_own_messages(CONN).unwrap(), 0);
}
