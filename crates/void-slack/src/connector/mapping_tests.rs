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
            },
        );
        let mut batch = vec![
            map_message_cached(&msg, &conv, &local.id, "test-slack", &users)
                .expect("history path keeps it"),
        ];
        connector.assign_group_context(&history_db, &local.id, "G1", &mut batch);
        connector.download_message_files(&mut batch).await;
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
        db.get_message(&format!("test-slack-{ts}"))
            .unwrap()
            .unwrap()
            .context_id
            .unwrap()
    };
    assert_eq!(ctx("1741700000.000100"), ctx("1741700600.000100"));
    assert_ne!(ctx("1741700600.000100"), ctx("1741709000.000100"));
}
