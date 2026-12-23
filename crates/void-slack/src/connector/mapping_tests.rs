//! The live (socket) path and the history path must produce the same row.

use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use void_core::db::Database;
use void_core::models::Message;

use super::sync_tests::test_connector;
use crate::api::{SlackConversation, SlackMessage};
use crate::connector::mapping::{map_conversation, map_message_cached};

fn private_channel() -> SlackConversation {
    SlackConversation {
        id: "G1".into(),
        name: Some("secret".into()),
        is_channel: Some(false),
        is_group: Some(false),
        is_im: Some(false),
        is_mpim: Some(false),
        is_private: Some(true),
        user: None,
        updated: None,
        is_member: None,
    }
}

fn comparable(mut m: Message) -> serde_json::Value {
    m.synced_at = None;
    serde_json::to_value(&m).unwrap()
}

/// SLK-13: the same message JSON gives the same stored row whether it came
/// from `conversations.history` or from a Socket Mode event.
#[tokio::test]
async fn socket_and_history_paths_store_identical_rows() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users.info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "user": {"id": "U1", "name": "alice", "real_name": "Alice"}
        })))
        .mount(&server)
        .await;
    let connector = test_connector(&server.uri());

    let cases = vec![
        serde_json::json!({"type": "message", "ts": "1741700000.000100", "user": "U1", "text": "plain"}),
        serde_json::json!({"type": "message", "subtype": "file_share", "ts": "1741700001.000100", "user": "U1", "text": "",
            "files": [{"id": "F1", "name": "a.png", "mimetype": "image/png", "url_private": "https://example.com/x"}]}),
        serde_json::json!({"type": "message", "ts": "1741700002.000100", "user": "U1", "text": "",
            "attachments": [{"fallback": "unfurled link"}]}),
        serde_json::json!({"type": "message", "subtype": "thread_broadcast", "ts": "1741700003.000100", "thread_ts": "1741690000.000100", "user": "U1", "text": "also in channel"}),
    ];

    let conv = private_channel();
    for event in cases {
        // History path.
        let history_db = Database::open_in_memory().unwrap();
        let local = map_conversation(&conv, "test-slack", &Default::default());
        history_db.upsert_conversation(&local).unwrap();
        let msg: SlackMessage = serde_json::from_value(event.clone()).unwrap();
        let users = connector.users.snapshot();
        let mut users = (*users).clone();
        users.insert(
            "U1".into(),
            crate::connector::mapping::CachedUser {
                name: "Alice".into(),
                avatar_url: None,
                handle: None,
            },
        );
        let mut batch = vec![
            map_message_cached(&msg, &conv, &local.id, "test-slack", &users)
                .expect("history path keeps it"),
        ];
        connector.assign_group_context(&history_db, &local.id, "G1", &mut batch);
        history_db.upsert_message(&batch[0]).unwrap();
        let from_history = history_db.get_message(&batch[0].id).unwrap().unwrap();

        // Socket path.
        let live_db = Database::open_in_memory().unwrap();
        live_db.upsert_conversation(&local).unwrap();
        let mut ev = event.clone();
        ev["channel"] = serde_json::json!("G1");
        connector
            .handle_socket_event(&serde_json::json!({ "event": ev }), &live_db)
            .await;
        let from_socket = live_db
            .get_message(&batch[0].id)
            .unwrap()
            .expect("socket path stores it");

        assert_eq!(
            comparable(from_socket),
            comparable(from_history),
            "event: {event}"
        );
    }
}

/// SLK-13: a private channel is reported as `private_channel` on the live
/// path too.
#[test]
fn private_channel_kind_is_kept_in_conversation_metadata() {
    let local = map_conversation(&private_channel(), "c", &Default::default());
    let flags: SlackConversation =
        serde_json::from_value(local.metadata.unwrap()["slack"].clone()).unwrap();
    let meta = crate::connector::mapping::build_metadata(&flags, &[], &Default::default()).unwrap();
    assert_eq!(meta["channel_kind"], "private_channel");
}

/// SLK-13: consecutive live messages share the 1-hour group of the message
/// stored before them, like a history batch would.
#[tokio::test]
async fn live_messages_join_the_previous_group() {
    let connector = test_connector("http://127.0.0.1:9");
    let db = Database::open_in_memory().unwrap();
    let conv = private_channel();
    db.upsert_conversation(&map_conversation(&conv, "test-slack", &Default::default()))
        .unwrap();
    for ts in [
        "1741700000.000100",
        "1741700600.000100",
        "1741709000.000100",
    ] {
        let ev = serde_json::json!({"event": {"type": "message", "channel": "G1", "ts": ts, "user": "", "text": "x"}});
        connector.handle_socket_event(&ev, &db).await;
    }
    let ctx = |ts: &str| {
        db.get_message(&format!("test-slack-G1-{ts}"))
            .unwrap()
            .unwrap()
            .context_id
            .unwrap()
    };
    assert_eq!(ctx("1741700000.000100"), ctx("1741700600.000100"));
    assert_ne!(ctx("1741700600.000100"), ctx("1741709000.000100"));
}

/// SLK-05: an edit updates the stored text (and is not a new message); a
/// deletion leaves a tombstone.
#[tokio::test]
async fn edits_and_deletions_are_applied() {
    let connector = test_connector("http://127.0.0.1:9");
    let db = Database::open_in_memory().unwrap();
    let conv = private_channel();
    db.upsert_conversation(&map_conversation(&conv, "test-slack", &Default::default()))
        .unwrap();
    let id = "test-slack-G1-1741700000.000100";
    let original = serde_json::json!({"event": {"type": "message", "channel": "G1",
        "ts": "1741700000.000100", "user": "", "text": "deploy at 5pm"}});
    connector.handle_socket_event(&original, &db).await;
    assert_eq!(
        db.get_message(id).unwrap().unwrap().body.as_deref(),
        Some("deploy at 5pm")
    );

    let edit = serde_json::json!({"event": {"type": "message", "subtype": "message_changed",
        "channel": "G1", "ts": "1741700100.000200",
        "message": {"type": "message", "ts": "1741700000.000100", "user": "", "text": "deploy cancelled",
            "edited": {"user": "U1", "ts": "1741700099.000000"}},
        "previous_message": {"ts": "1741700000.000100", "text": "deploy at 5pm"}}});
    connector.handle_socket_event(&edit, &db).await;
    let edited = db.get_message(id).unwrap().unwrap();
    assert_eq!(edited.body.as_deref(), Some("deploy cancelled"));
    assert_eq!(edited.edited_at(), Some(1741700099));
    // A history page read before the edit does not bring the old text back.
    connector.handle_socket_event(&original, &db).await;
    let kept = db.get_message(id).unwrap().unwrap();
    assert_eq!(kept.body.as_deref(), Some("deploy cancelled"));
    // The edit event's own ts is not stored as a message.
    assert!(db
        .get_message("test-slack-G1-1741700100.000200")
        .unwrap()
        .is_none());
    // Re-upserting the same row is not "new" (no second hook).
    assert!(!db.upsert_message(&edited).unwrap());

    // A deletion in another channel with the same ts is ignored.
    let other = serde_json::json!({"event": {"type": "message", "subtype": "message_deleted",
        "channel": "C999", "deleted_ts": "1741700000.000100", "ts": "1741700200.000300"}});
    connector.handle_socket_event(&other, &db).await;
    assert!(db.get_message(id).unwrap().is_some());

    let delete = serde_json::json!({"event": {"type": "message", "subtype": "message_deleted",
        "channel": "G1", "deleted_ts": "1741700000.000100", "ts": "1741700200.000300"}});
    connector.handle_socket_event(&delete, &db).await;
    let tombstone = db.get_message(id).unwrap().unwrap();
    assert_eq!(tombstone.deleted_at(), Some(1741700200));
    assert_eq!(tombstone.body, None);
    assert_eq!(tombstone.metadata.unwrap()["channel_id"], "G1");
    connector.handle_socket_event(&original, &db).await;
    assert_eq!(db.get_message(id).unwrap().unwrap().body, None);
}

/// A deletion received while the history page holding the message is on its
/// way, and the head of a thread, which Slack replaces with a placeholder.
#[tokio::test]
async fn early_and_thread_head_deletions_leave_a_tombstone() {
    let connector = test_connector("http://127.0.0.1:9");
    let db = Database::open_in_memory().unwrap();
    db.upsert_conversation(&map_conversation(
        &private_channel(),
        "test-slack",
        &Default::default(),
    ))
    .unwrap();
    let message = |ts: &str| {
        serde_json::json!({"event": {"type": "message", "channel": "G1",
            "ts": ts, "user": "", "text": "secret"}})
    };
    let early = serde_json::json!({"event": {"type": "message", "subtype": "message_deleted",
        "channel": "G1", "deleted_ts": "1741700000.000100", "ts": "1741700001.000300"}});
    connector.handle_socket_event(&early, &db).await;
    connector
        .handle_socket_event(&message("1741700000.000100"), &db)
        .await;

    connector
        .handle_socket_event(&message("1741700050.000100"), &db)
        .await;
    let head = serde_json::json!({"event": {"type": "message", "subtype": "message_changed",
        "channel": "G1", "ts": "1741700060.000200", "message": {"type": "message",
        "subtype": "tombstone", "hidden": true, "ts": "1741700050.000100",
        "text": "This message was deleted."}}});
    connector.handle_socket_event(&head, &db).await;

    for (ts, at) in [
        ("1741700000.000100", 1741700001),
        ("1741700050.000100", 1741700060),
    ] {
        let stored = db
            .get_message(&format!("test-slack-G1-{ts}"))
            .unwrap()
            .unwrap();
        assert_eq!(
            (stored.body.as_ref(), stored.deleted_at()),
            (None, Some(at))
        );
    }
}

/// SLK-14: a `ts` is unique per channel only; the same `ts` in two
/// channels is stored as two messages (identity `channel:ts`).
#[tokio::test]
async fn ts_collision_across_channels_does_not_overwrite() {
    let connector = test_connector("http://127.0.0.1:9");
    let db = Database::open_in_memory().unwrap();
    let mut other = private_channel();
    other.id = "G2".into();
    for conv in [private_channel(), other] {
        db.upsert_conversation(&map_conversation(&conv, "test-slack", &Default::default()))
            .unwrap();
    }
    for (channel, text) in [("G1", "first"), ("G2", "second")] {
        let ev = serde_json::json!({"event": {"type": "message", "channel": channel,
            "ts": "1741700000.000100", "user": "", "text": text}});
        connector.handle_socket_event(&ev, &db).await;
    }
    for (channel, text) in [("G1", "first"), ("G2", "second")] {
        let stored = db
            .get_message(&format!("test-slack-{channel}-1741700000.000100"))
            .unwrap()
            .unwrap();
        assert_eq!(stored.body.as_deref(), Some(text));
        assert_eq!(stored.conversation_id, format!("test-slack-{channel}"));
        assert_eq!(stored.external_id, format!("{channel}:1741700000.000100"));
    }
}

/// CORE-04: messages sent by the authorizing user are flagged `is_from_me`
/// so `new_message` hooks skip them.
#[tokio::test]
async fn own_messages_are_flagged() {
    let connector = test_connector("http://127.0.0.1:9");
    connector.self_user_id.set("UME".into()).unwrap();
    let db = Database::open_in_memory().unwrap();
    db.upsert_conversation(&map_conversation(
        &private_channel(),
        "test-slack",
        &Default::default(),
    ))
    .unwrap();
    for (ts, user) in [("1741700000.000100", "UME"), ("1741700001.000100", "")] {
        let ev = serde_json::json!({"event": {"type": "message", "channel": "G1", "ts": ts, "user": user, "text": "x"}});
        connector.handle_socket_event(&ev, &db).await;
    }
    let mine = db
        .get_message("test-slack-G1-1741700000.000100")
        .unwrap()
        .unwrap();
    assert_eq!(mine.metadata.unwrap()["is_from_me"], true);
    assert_eq!(mine.is_from_me, Some(true));
    let other = db
        .get_message("test-slack-G1-1741700001.000100")
        .unwrap()
        .unwrap();
    assert!(other.metadata.unwrap().get("is_from_me").is_none());
    assert_eq!(other.is_from_me, Some(false));
}

/// GH-226: messages stored before `is_from_me` was, once the user is known.
#[test]
fn old_messages_are_attributed_to_their_sender() {
    let connector = test_connector("http://127.0.0.1:9");
    let db = Database::open_in_memory().unwrap();
    let conv = void_core::test_fixtures::make_conversation("c", "test-slack", "C1");
    db.upsert_conversation(&conv).unwrap();
    for (id, sender) in [("mine", "UME"), ("bob", "U2"), ("app", "")] {
        let mut m = void_core::test_fixtures::make_message(id, "c", "test-slack", "hi", 1);
        m.sender = sender.into();
        db.upsert_message(&m).unwrap();
    }
    let flag = |id: &str| db.get_message(id).unwrap().unwrap().is_from_me;
    connector.store_own_id(&db).unwrap();
    assert_eq!(flag("mine"), None, "auth.test did not answer yet");

    connector.self_user_id.set("UME".into()).unwrap();
    connector.store_own_id(&db).unwrap();
    assert_eq!(flag("mine"), Some(true));
    assert_eq!(flag("bob"), Some(false));
    assert_eq!(flag("app"), Some(false));
    assert_eq!(db.identity("test-slack").unwrap().unwrap().ids, ["UME"]);
}
