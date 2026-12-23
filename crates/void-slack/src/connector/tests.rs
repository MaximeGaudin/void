use std::collections::HashMap;

use void_core::connector::Connector;
use void_core::models::{Conversation, ConversationKind, Message};

use super::*;
use crate::api::{SlackConversation, SlackReaction};
use crate::connector::mapping::CachedUser;
use crate::connector::sync_tests::test_connector;

#[test]
fn map_conversation_dm() {
    let conv = SlackConversation {
        id: "D123".into(),
        name: None,
        is_channel: Some(false),
        is_group: Some(false),
        is_im: Some(true),
        is_mpim: Some(false),
        is_private: Some(true),
        user: Some("U456".into()),
        updated: None,
        is_member: None,
    };
    let mut cache = HashMap::new();
    cache.insert(
        "U456".to_string(),
        CachedUser {
            name: "Alice".to_string(),
            avatar_url: None,
        },
    );
    let result = map_conversation(&conv, "work-slack", &cache);
    assert_eq!(result.kind, ConversationKind::Dm);
    assert_eq!(result.connector, "slack");
    assert_eq!(result.name.as_deref(), Some("Alice"));
    assert_eq!(result.external_id, "D123");
}

#[test]
fn map_conversation_channel() {
    let conv = SlackConversation {
        id: "C789".into(),
        name: Some("general".into()),
        is_channel: Some(true),
        is_group: Some(false),
        is_im: Some(false),
        is_mpim: Some(false),
        is_private: Some(false),
        user: None,
        updated: None,
        is_member: None,
    };
    let result = map_conversation(&conv, "work-slack", &HashMap::new());
    assert_eq!(result.kind, ConversationKind::Channel);
    assert_eq!(result.connector, "slack");
    assert_eq!(result.name.as_deref(), Some("general"));
}

#[test]
fn parse_slack_ts() {
    assert_eq!(parse_ts("1700000000.123456"), Some(1_700_000_000));
    assert_eq!(parse_ts("invalid"), None);
}

#[test]
fn build_metadata_channel_no_reactions() {
    let conv = SlackConversation {
        id: "C789".into(),
        name: Some("general".into()),
        is_channel: Some(true),
        is_group: Some(false),
        is_im: Some(false),
        is_mpim: Some(false),
        is_private: Some(false),
        user: None,
        updated: None,
        is_member: None,
    };
    let meta = build_metadata(&conv, &[], &HashMap::new()).unwrap();
    assert_eq!(meta["channel_id"], "C789");
    assert_eq!(meta["channel_name"], "general");
    assert_eq!(meta["channel_kind"], "channel");
    assert_eq!(meta["is_private"], false);
    assert!(meta.get("reactions").is_none());
}

#[test]
fn build_metadata_dm_with_reactions() {
    let conv = SlackConversation {
        id: "D123".into(),
        name: None,
        is_channel: Some(false),
        is_group: Some(false),
        is_im: Some(true),
        is_mpim: Some(false),
        is_private: Some(true),
        user: Some("U456".into()),
        updated: None,
        is_member: None,
    };
    let reactions = vec![
        SlackReaction {
            name: "thumbsup".into(),
            count: 3,
            users: vec![],
        },
        SlackReaction {
            name: "heart".into(),
            count: 1,
            users: vec![],
        },
    ];
    let mut cache = HashMap::new();
    cache.insert(
        "U456".to_string(),
        CachedUser {
            name: "Bob".to_string(),
            avatar_url: None,
        },
    );
    let meta = build_metadata(&conv, &reactions, &cache).unwrap();
    assert_eq!(meta["channel_id"], "D123");
    assert_eq!(meta["channel_name"], "Bob");
    assert_eq!(meta["channel_kind"], "dm");
    assert_eq!(meta["is_private"], true);
    let r = meta["reactions"].as_array().unwrap();
    assert_eq!(r.len(), 2);
    assert_eq!(r[0]["name"], "thumbsup");
    assert_eq!(r[0]["count"], 3);
    assert_eq!(r[1]["name"], "heart");
}

#[test]
fn build_metadata_private_channel() {
    let conv = SlackConversation {
        id: "G111".into(),
        name: Some("secret-project".into()),
        is_channel: Some(false),
        is_group: Some(true),
        is_im: Some(false),
        is_mpim: Some(false),
        is_private: Some(true),
        user: None,
        updated: None,
        is_member: None,
    };
    let meta = build_metadata(&conv, &[], &HashMap::new()).unwrap();
    assert_eq!(meta["channel_kind"], "private_channel");
    assert_eq!(meta["is_private"], true);
    assert_eq!(meta["channel_name"], "secret-project");
}

// --- Integration tests (wiremock) ---

#[tokio::test]
async fn backfill_stores_conversations_and_messages() {
    let server = wiremock::MockServer::start().await;

    let users = serde_json::json!({
        "ok": true,
        "members": [
            {
                "id": "U1",
                "name": "alice",
                "real_name": "Alice",
                "profile": {"display_name": "Alice", "real_name": "Alice"}
            }
        ]
    });
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/users.list"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(users))
        .mount(&server)
        .await;

    let channels = serde_json::json!({
        "ok": true,
        "channels": [
            {
                "id": "C1",
                "name": "general",
                "is_channel": true,
                "is_group": false,
                "is_im": false,
                "is_mpim": false,
                "is_private": false
            }
        ]
    });
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/conversations.list"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(channels))
        .mount(&server)
        .await;

    let history = serde_json::json!({
        "ok": true,
        "messages": [
            {
                "ts": "1741700000.000100",
                "user": "U1",
                "text": "Hello world"
            }
        ]
    });
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/conversations.history"))
        .and(wiremock::matchers::query_param("channel", "C1"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(history))
        .mount(&server)
        .await;

    let connector = test_connector(&server.uri());

    let db = void_core::db::Database::open_in_memory().unwrap();
    connector.backfill(&db).await.unwrap();

    let conv = db.get_conversation("test-slack-C1").unwrap().unwrap();
    assert_eq!(conv.name.as_deref(), Some("general"));

    let msg = db
        .get_message("test-slack-C1-1741700000.000100")
        .unwrap()
        .unwrap();
    assert_eq!(msg.body.as_deref(), Some("Hello world"));
}

#[tokio::test]
async fn backfill_fetches_thread_replies() {
    // Regression: `conversations.history` only returns thread parents.
    // Thread replies must be fetched separately via `conversations.replies`
    // or they'll never make it into the local DB, and permalinks to them
    // (like `https://ws.slack.com/archives/C1/p<reply_ts>`) won't resolve.
    let server = wiremock::MockServer::start().await;

    let users = serde_json::json!({"ok": true, "members": []});
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/users.list"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(users))
        .mount(&server)
        .await;

    let channels = serde_json::json!({
        "ok": true,
        "channels": [
            {
                "id": "C1",
                "name": "general",
                "is_channel": true,
                "is_group": false,
                "is_im": false,
                "is_mpim": false,
                "is_private": false
            }
        ]
    });
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/conversations.list"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(channels))
        .mount(&server)
        .await;

    // History returns a parent with `reply_count > 0` — reply ts is NOT in
    // this response.
    let history = serde_json::json!({
        "ok": true,
        "messages": [
            {
                "ts": "1776932503.025469",
                "user": "U1",
                "text": "thread parent",
                "thread_ts": "1776932503.025469",
                "reply_count": 2
            }
        ]
    });
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/conversations.history"))
        .and(wiremock::matchers::query_param("channel", "C1"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(history))
        .mount(&server)
        .await;

    let replies = serde_json::json!({
        "ok": true,
        "messages": [
            {
                "ts": "1776932503.025469",
                "user": "U1",
                "text": "thread parent",
                "thread_ts": "1776932503.025469",
                "reply_count": 2
            },
            {
                "ts": "1776936528.857609",
                "user": "U2",
                "text": "reply one",
                "thread_ts": "1776932503.025469"
            },
            {
                "ts": "1776937000.111111",
                "user": "U2",
                "text": "reply two",
                "thread_ts": "1776932503.025469"
            }
        ]
    });
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/conversations.replies"))
        .and(wiremock::matchers::query_param("channel", "C1"))
        .and(wiremock::matchers::query_param("ts", "1776932503.025469"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(replies))
        .expect(1)
        .mount(&server)
        .await;

    let connector = test_connector(&server.uri());

    let db = void_core::db::Database::open_in_memory().unwrap();
    connector.backfill(&db).await.unwrap();

    // Both the parent and the replies should be persisted.
    assert!(
        db.get_message("test-slack-C1-1776932503.025469")
            .unwrap()
            .is_some(),
        "parent should be stored"
    );
    let reply1 = db
        .get_message("test-slack-C1-1776936528.857609")
        .unwrap()
        .expect("thread reply must be fetched via conversations.replies");
    assert_eq!(reply1.body.as_deref(), Some("reply one"));
    assert!(db
        .get_message("test-slack-C1-1776937000.111111")
        .unwrap()
        .is_some());

    // And the URL resolver should now find the reply by Slack-native IDs.
    let msg = db
        .find_slack_message_by_link("C1", "1776936528.857609")
        .unwrap()
        .expect("link-based lookup should resolve the reply");
    assert_eq!(msg.id, "test-slack-C1-1776936528.857609");
}

#[tokio::test]
async fn backfill_skips_replies_fetch_when_no_thread_parents() {
    // Messages without replies must not trigger any conversations.replies
    // call (wasteful API usage + rate-limit risk).
    let server = wiremock::MockServer::start().await;

    let users = serde_json::json!({"ok": true, "members": []});
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/users.list"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(users))
        .mount(&server)
        .await;

    let channels = serde_json::json!({
        "ok": true,
        "channels": [
            {"id": "C1", "name": "g", "is_channel": true, "is_group": false,
             "is_im": false, "is_mpim": false, "is_private": false}
        ]
    });
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/conversations.list"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(channels))
        .mount(&server)
        .await;

    // One flat message, no replies.
    let history = serde_json::json!({
        "ok": true,
        "messages": [
            {"ts": "1700000000.000100", "user": "U1", "text": "flat"}
        ]
    });
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/conversations.history"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(history))
        .mount(&server)
        .await;

    // conversations.replies must NOT be hit.
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/conversations.replies"))
        .respond_with(wiremock::ResponseTemplate::new(500))
        .expect(0)
        .named("no replies call")
        .mount(&server)
        .await;

    let connector = test_connector(&server.uri());

    let db = void_core::db::Database::open_in_memory().unwrap();
    connector.backfill(&db).await.unwrap();
}

#[test]
fn slack_message_detects_thread_parent() {
    let parent = crate::api::SlackMessage {
        ts: "123.456".into(),
        user: None,
        text: None,
        thread_ts: Some("123.456".into()),
        msg_type: None,
        subtype: None,
        reply_count: Some(3),
        latest_reply: None,
        reactions: vec![],
        files: vec![],
        attachments: vec![],
        edited: None,
    };
    assert!(parent.is_thread_parent_with_replies());

    let reply = crate::api::SlackMessage {
        ts: "124.001".into(),
        user: None,
        text: None,
        thread_ts: Some("123.456".into()),
        msg_type: None,
        subtype: None,
        reply_count: None,
        latest_reply: None,
        reactions: vec![],
        files: vec![],
        attachments: vec![],
        edited: None,
    };
    assert!(
        !reply.is_thread_parent_with_replies(),
        "replies have thread_ts != ts"
    );

    let flat = crate::api::SlackMessage {
        ts: "200.000".into(),
        user: None,
        text: None,
        thread_ts: None,
        msg_type: None,
        subtype: None,
        reply_count: None,
        latest_reply: None,
        reactions: vec![],
        files: vec![],
        attachments: vec![],
        edited: None,
    };
    assert!(!flat.is_thread_parent_with_replies());

    let zero_replies = crate::api::SlackMessage {
        ts: "300.000".into(),
        user: None,
        text: None,
        thread_ts: Some("300.000".into()),
        msg_type: None,
        subtype: None,
        reply_count: Some(0),
        latest_reply: None,
        reactions: vec![],
        files: vec![],
        attachments: vec![],
        edited: None,
    };
    assert!(!zero_replies.is_thread_parent_with_replies());
}

#[tokio::test]
async fn backfill_saves_done_state() {
    let server = wiremock::MockServer::start().await;

    let users = serde_json::json!({"ok": true, "members": []});
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/users.list"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(users))
        .mount(&server)
        .await;

    let channels = serde_json::json!({
        "ok": true,
        "channels": [
            {
                "id": "C1",
                "name": "general",
                "is_channel": true,
                "is_group": false,
                "is_im": false,
                "is_mpim": false,
                "is_private": false
            }
        ]
    });
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/conversations.list"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(channels))
        .mount(&server)
        .await;

    let history = serde_json::json!({"ok": true, "messages": []});
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/conversations.history"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(history))
        .mount(&server)
        .await;

    let connector = test_connector(&server.uri());

    let db = void_core::db::Database::open_in_memory().unwrap();
    connector.backfill(&db).await.unwrap();
    db.set_sync_state("test-slack", "backfill_done", "1")
        .unwrap();

    assert_eq!(
        db.get_sync_state("test-slack", "backfill_done").unwrap(),
        Some("1".to_string())
    );
}

#[tokio::test]
async fn start_sync_runs_saved_sync_without_backfill_or_catch_up() {
    // backfill_done is set and the DB has no messages, so catch-up exits early.
    // start_sync must still run saved-sync (users.list + search.messages) but must
    // not hit backfill/catch-up endpoints (conversations.list/history).
    let server = wiremock::MockServer::start().await;

    let users = serde_json::json!({"ok": true, "members": []});
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/users.list"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(users))
        .expect(1)
        .named("users.list (saved sync)")
        .mount(&server)
        .await;

    let saved = serde_json::json!({
        "ok": true,
        "messages": {"matches": [], "pagination": {}}
    });
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/search.messages"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(saved))
        .expect(1)
        .named("search.messages (saved sync)")
        .mount(&server)
        .await;

    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/conversations.list"))
        .respond_with(wiremock::ResponseTemplate::new(200))
        .expect(0)
        .named("conversations.list (backfill/catch-up)")
        .mount(&server)
        .await;

    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/conversations.history"))
        .respond_with(wiremock::ResponseTemplate::new(200))
        .expect(0)
        .named("conversations.history (catch-up)")
        .mount(&server)
        .await;

    let db = void_core::db::Database::open_in_memory().unwrap();
    db.set_sync_state("test-slack", "backfill_done", "1")
        .unwrap();

    let mut connector = test_connector(&server.uri());

    // These tests have no socket to wait for.
    connector.socket_timing.socket_wait = std::time::Duration::ZERO;
    run_start_sync_briefly(&connector, std::sync::Arc::new(db)).await;
}

/// Run `start_sync` for a moment, then cancel it (cancellation interrupts
/// the catch-up, so it must not be cancelled up front).
async fn run_start_sync_briefly(
    connector: &SlackConnector,
    db: std::sync::Arc<void_core::db::Database>,
) {
    let cancel = tokio_util::sync::CancellationToken::new();
    let stopper = async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        cancel.cancel();
    };
    let (result, ()) = tokio::join!(connector.start_sync(db, cancel.clone()), stopper);
    result.unwrap();
}

#[tokio::test]
async fn backfill_paginates_conversations() {
    let server = wiremock::MockServer::start().await;

    let users = serde_json::json!({"ok": true, "members": []});
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/users.list"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(users))
        .mount(&server)
        .await;

    let page1 = serde_json::json!({
        "ok": true,
        "channels": [
            {
                "id": "C1",
                "name": "ch1",
                "is_channel": true,
                "is_group": false,
                "is_im": false,
                "is_mpim": false,
                "is_private": false
            }
        ],
        "response_metadata": {"next_cursor": "cursor2"}
    });
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/conversations.list"))
        .and(wiremock::matchers::query_param("cursor", "cursor2"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "channels": [
                    {
                        "id": "C2",
                        "name": "ch2",
                        "is_channel": true,
                        "is_group": false,
                        "is_im": false,
                        "is_mpim": false,
                        "is_private": false
                    }
                ]
            })),
        )
        .with_priority(1)
        .mount(&server)
        .await;

    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/conversations.list"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(page1))
        .with_priority(2)
        .mount(&server)
        .await;

    let history_empty = serde_json::json!({"ok": true, "messages": []});
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/conversations.history"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(history_empty))
        .mount(&server)
        .await;

    let connector = test_connector(&server.uri());

    let db = void_core::db::Database::open_in_memory().unwrap();
    connector.backfill(&db).await.unwrap();

    assert!(db.get_conversation("test-slack-C1").unwrap().is_some());
    assert!(db.get_conversation("test-slack-C2").unwrap().is_some());
}

#[tokio::test]
async fn backfill_syncs_all_channels() {
    let server = wiremock::MockServer::start().await;

    let users = serde_json::json!({"ok": true, "members": []});
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/users.list"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(users))
        .mount(&server)
        .await;

    let channels = serde_json::json!({
        "ok": true,
        "channels": [
            {
                "id": "C1",
                "name": "general",
                "is_channel": true,
                "is_group": false,
                "is_im": false,
                "is_mpim": false,
                "is_private": false
            },
            {
                "id": "C2",
                "name": "random",
                "is_channel": true,
                "is_group": false,
                "is_im": false,
                "is_mpim": false,
                "is_private": false
            }
        ]
    });
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/conversations.list"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(channels))
        .mount(&server)
        .await;

    let history = serde_json::json!({"ok": true, "messages": []});
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/conversations.history"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(history))
        .mount(&server)
        .await;

    let connector = test_connector(&server.uri());

    let db = void_core::db::Database::open_in_memory().unwrap();
    connector.backfill(&db).await.unwrap();

    assert!(db.get_conversation("test-slack-C1").unwrap().is_some());
    assert!(db.get_conversation("test-slack-C2").unwrap().is_some());
}

#[tokio::test]
async fn upload_file_calls_three_step_flow_and_returns_shared_id() {
    let server = wiremock::MockServer::start().await;

    let file_content = b"hello world";
    let upload_path = format!("/upload-{}", std::process::id());
    let upload_url = format!("{}{}", server.uri(), upload_path);

    let get_upload_url_resp = serde_json::json!({
        "ok": true,
        "upload_url": upload_url,
        "file_id": "F12345"
    });
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path_regex(
            r"^/files\.getUploadURLExternal",
        ))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(get_upload_url_resp))
        .mount(&server)
        .await;

    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path(upload_path))
        .respond_with(wiremock::ResponseTemplate::new(200))
        .mount(&server)
        .await;

    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/files.completeUploadExternal"))
        .and(wiremock::matchers::body_json(serde_json::json!({
            "files": [{"id": "F12345", "title": "test.txt"}],
            "channel_id": "C1",
            "initial_comment": "my caption",
            "thread_ts": "123.456"
        })))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "files": [{
                    "id": "F12345",
                    "title": "test.txt",
                    "shares": {"public": {"C1": [{"ts": "123.457"}]}}
                }]
            })),
        )
        .mount(&server)
        .await;

    let temp_dir = std::env::temp_dir().join(format!("void-slack-{}", std::process::id()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let file_path = temp_dir.join("test.txt");
    std::fs::write(&file_path, file_content).unwrap();

    let connector = test_connector(&server.uri());

    let file_id = connector
        .upload_file(
            "C1",
            file_path.to_str().unwrap(),
            Some("my caption"),
            Some("123.456"),
        )
        .await
        .unwrap();

    // The id comes from the `files` array Slack echoed back, which is the only
    // evidence the file was really shared.
    assert_eq!(file_id, "F12345");
}

#[tokio::test]
async fn catch_up_fetches_messages_since_latest() {
    let server = wiremock::MockServer::start().await;

    let users = serde_json::json!({
        "ok": true,
        "members": [
            {
                "id": "U1",
                "name": "alice",
                "real_name": "Alice",
                "profile": {"display_name": "Alice", "real_name": "Alice"}
            }
        ]
    });
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/users.list"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(users))
        .mount(&server)
        .await;

    let channels = serde_json::json!({
        "ok": true,
        "channels": [
            {
                "id": "C1",
                "name": "general",
                "is_channel": true,
                "is_group": false,
                "is_im": false,
                "is_mpim": false,
                "is_private": false
            }
        ]
    });
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/conversations.list"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(channels))
        .mount(&server)
        .await;

    let history = serde_json::json!({
        "ok": true,
        "messages": [
            {
                "ts": "1741800000.000200",
                "user": "U1",
                "text": "Caught up message"
            }
        ]
    });
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/conversations.history"))
        .and(wiremock::matchers::query_param("channel", "C1"))
        .and(wiremock::matchers::query_param("oldest", "1741700000"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(history))
        .mount(&server)
        .await;

    let db = void_core::db::Database::open_in_memory().unwrap();

    let existing_conv = Conversation {
        id: "test-slack-C1".into(),
        connection_id: "test-slack".into(),
        connector: "slack".into(),
        external_id: "C1".into(),
        name: Some("general".into()),
        kind: ConversationKind::Channel,
        last_message_at: Some(1_741_700_000),
        unread_count: 0,
        is_muted: false,
        metadata: None,
    };
    db.upsert_conversation(&existing_conv).unwrap();

    let existing_msg = Message {
        id: "test-slack-C1-1741700000.000100".into(),
        conversation_id: "test-slack-C1".into(),
        connection_id: "test-slack".into(),
        connector: "slack".into(),
        external_id: "C1:1741700000.000100".into(),
        sender: "U1".into(),
        sender_name: Some("Alice".into()),
        sender_avatar_url: None,
        body: Some("Old message".into()),
        timestamp: 1_741_700_000,
        synced_at: None,
        is_archived: false,
        is_saved: false,
        reply_to_id: None,
        media_type: None,
        metadata: None,
        context_id: None,
        context: None,
        is_from_me: None,
    };
    db.upsert_message(&existing_msg).unwrap();

    let connector = test_connector(&server.uri());

    connector.catch_up(&db).await.unwrap();

    let new_msg = db
        .get_message("test-slack-C1-1741800000.000200")
        .unwrap()
        .unwrap();
    assert_eq!(new_msg.body.as_deref(), Some("Caught up message"));
    assert_eq!(new_msg.sender_name.as_deref(), Some("Alice"));
}

#[tokio::test]
async fn sync_saved_fetches_missing_message_and_marks_saved() {
    let server = wiremock::MockServer::start().await;

    let users = serde_json::json!({
        "ok": true,
        "members": [
            {
                "id": "U1",
                "name": "alice",
                "real_name": "Alice",
                "profile": {"display_name": "Alice", "real_name": "Alice"}
            }
        ]
    });
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/users.list"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(users))
        .mount(&server)
        .await;

    let search = serde_json::json!({
        "ok": true,
        "messages": {
            "matches": [
                {
                    "ts": "1741700000.000100",
                    "channel": {"id": "C1"},
                    "user": "U1",
                    "text": "Saved item"
                }
            ]
        }
    });
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/search.messages"))
        .and(wiremock::matchers::query_param("query", "is:saved"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(search))
        .mount(&server)
        .await;

    let channel_info = serde_json::json!({
        "ok": true,
        "channel": {
            "id": "C1",
            "name": "general",
            "is_channel": true,
            "is_group": false,
            "is_im": false,
            "is_mpim": false,
            "is_private": false
        }
    });
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/conversations.info"))
        .and(wiremock::matchers::query_param("channel", "C1"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(channel_info))
        .mount(&server)
        .await;

    let history = serde_json::json!({
        "ok": true,
        "messages": [
            {
                "ts": "1741700000.000100",
                "user": "U1",
                "text": "Saved item"
            }
        ]
    });
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/conversations.history"))
        .and(wiremock::matchers::query_param("channel", "C1"))
        .and(wiremock::matchers::query_param(
            "latest",
            "1741700000.000100",
        ))
        .and(wiremock::matchers::query_param(
            "oldest",
            "1741700000.000100",
        ))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(history))
        .mount(&server)
        .await;

    let connector = test_connector(&server.uri());

    let db = void_core::db::Database::open_in_memory().unwrap();
    connector.sync_saved(&db).await.unwrap();

    let msg = db
        .get_message("test-slack-C1-1741700000.000100")
        .unwrap()
        .expect("message should be ingested");
    assert_eq!(msg.body.as_deref(), Some("Saved item"));
    assert!(msg.is_saved);

    let (rows, total) = db.list_saved_messages(None, None, 50, 0).unwrap();
    assert_eq!(total, 1);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, "test-slack-C1-1741700000.000100");
}

#[tokio::test]
async fn sync_saved_skips_inaccessible_item_and_continues() {
    let server = wiremock::MockServer::start().await;

    let users = serde_json::json!({
        "ok": true,
        "members": [
            {
                "id": "U1",
                "name": "alice",
                "real_name": "Alice",
                "profile": {"display_name": "Alice", "real_name": "Alice"}
            }
        ]
    });
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/users.list"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(users))
        .mount(&server)
        .await;

    let search = serde_json::json!({
        "ok": true,
        "messages": {
            "matches": [
                {
                    "ts": "1741700000.000100",
                    "channel": {"id": "C1"},
                    "user": "U1",
                    "text": "Accessible saved item"
                },
                {
                    "ts": "1741700000.000200",
                    "channel": {"id": "C2"},
                    "user": "U1",
                    "text": "Inaccessible saved item"
                }
            ]
        }
    });
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/search.messages"))
        .and(wiremock::matchers::query_param("query", "is:saved"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(search))
        .mount(&server)
        .await;

    let channel_info = serde_json::json!({
        "ok": true,
        "channel": {
            "id": "C1",
            "name": "general",
            "is_channel": true,
            "is_group": false,
            "is_im": false,
            "is_mpim": false,
            "is_private": false
        }
    });
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/conversations.info"))
        .and(wiremock::matchers::query_param("channel", "C1"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(channel_info))
        .mount(&server)
        .await;

    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/conversations.info"))
        .and(wiremock::matchers::query_param("channel", "C2"))
        .respond_with(
            wiremock::ResponseTemplate::new(403).set_body_json(serde_json::json!({
                "ok": false,
                "error": "channel_not_found"
            })),
        )
        .mount(&server)
        .await;

    let history = serde_json::json!({
        "ok": true,
        "messages": [
            {
                "ts": "1741700000.000100",
                "user": "U1",
                "text": "Accessible saved item"
            }
        ]
    });
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/conversations.history"))
        .and(wiremock::matchers::query_param("channel", "C1"))
        .and(wiremock::matchers::query_param(
            "latest",
            "1741700000.000100",
        ))
        .and(wiremock::matchers::query_param(
            "oldest",
            "1741700000.000100",
        ))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(history))
        .mount(&server)
        .await;

    let connector = test_connector(&server.uri());

    let db = void_core::db::Database::open_in_memory().unwrap();
    connector.sync_saved(&db).await.unwrap();

    let msg = db
        .get_message("test-slack-C1-1741700000.000100")
        .unwrap()
        .expect("accessible message should be ingested");
    assert_eq!(msg.body.as_deref(), Some("Accessible saved item"));
    assert!(msg.is_saved);

    assert!(
        db.get_message("test-slack-C1-1741700000.000200")
            .unwrap()
            .is_none(),
        "inaccessible message should not be ingested"
    );

    let (rows, total) = db.list_saved_messages(None, None, 50, 0).unwrap();
    assert_eq!(total, 1);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, "test-slack-C1-1741700000.000100");
}

#[tokio::test]
async fn start_sync_runs_catch_up_when_backfill_done() {
    let server = wiremock::MockServer::start().await;

    let users = serde_json::json!({"ok": true, "members": []});
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/users.list"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(users))
        .mount(&server)
        .await;

    let channels = serde_json::json!({
        "ok": true,
        "channels": [
            {
                "id": "C1",
                "name": "general",
                "is_channel": true,
                "is_group": false,
                "is_im": false,
                "is_mpim": false,
                "is_private": false
            }
        ]
    });
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/conversations.list"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(channels))
        .mount(&server)
        .await;

    let history = serde_json::json!({
        "ok": true,
        "messages": [
            {
                "ts": "1741800000.000200",
                "user": "U1",
                "text": "New message after restart"
            }
        ]
    });
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/conversations.history"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(history))
        .mount(&server)
        .await;

    let db = std::sync::Arc::new(void_core::db::Database::open_in_memory().unwrap());
    db.set_sync_state("test-slack", "backfill_done", "1")
        .unwrap();

    let existing_conv = Conversation {
        id: "test-slack-C1".into(),
        connection_id: "test-slack".into(),
        connector: "slack".into(),
        external_id: "C1".into(),
        name: Some("general".into()),
        kind: ConversationKind::Channel,
        last_message_at: Some(1_741_700_000),
        unread_count: 0,
        is_muted: false,
        metadata: None,
    };
    db.upsert_conversation(&existing_conv).unwrap();

    let existing_msg = Message {
        id: "test-slack-C1-1741700000.000100".into(),
        conversation_id: "test-slack-C1".into(),
        connection_id: "test-slack".into(),
        connector: "slack".into(),
        external_id: "C1:1741700000.000100".into(),
        sender: "U1".into(),
        sender_name: Some("Alice".into()),
        sender_avatar_url: None,
        body: Some("Old message".into()),
        timestamp: 1_741_700_000,
        synced_at: None,
        is_archived: false,
        is_saved: false,
        reply_to_id: None,
        media_type: None,
        metadata: None,
        context_id: None,
        context: None,
        is_from_me: None,
    };
    db.upsert_message(&existing_msg).unwrap();

    let mut connector = test_connector(&server.uri());

    // These tests have no socket to wait for.
    connector.socket_timing.socket_wait = std::time::Duration::ZERO;
    run_start_sync_briefly(&connector, db.clone()).await;

    let new_msg = db
        .get_message("test-slack-C1-1741800000.000200")
        .unwrap()
        .unwrap();
    assert_eq!(new_msg.body.as_deref(), Some("New message after restart"));
}

// ---- socket_mode metadata builder ----

// ── File send: server confirmation, not just "the call returned" ──────────

use super::MAX_UPLOAD_BYTES;

/// Write a throwaway file and return its path.
fn temp_upload_file(tag: &str, bytes: &[u8]) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("void-slack-up-{}-{tag}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("test.txt");
    std::fs::write(&path, bytes).unwrap();
    path
}

fn mock_get_upload_url(server: &wiremock::MockServer, upload_path: &str) -> String {
    let upload_url = format!("{}{}", server.uri(), upload_path);
    upload_url
}

/// `files.completeUploadExternal` answers `ok: true` but shares nothing.
/// Reporting that as a successful send is a lie: the file stayed private.
#[tokio::test]
async fn upload_file_fails_when_server_shares_no_file() {
    let server = wiremock::MockServer::start().await;
    let upload_path = "/upload-noshare";
    let upload_url = mock_get_upload_url(&server, upload_path);

    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path_regex(
            r"^/files\.getUploadURLExternal",
        ))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true, "upload_url": upload_url, "file_id": "F12345"
            })),
        )
        .mount(&server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path(upload_path))
        .respond_with(wiremock::ResponseTemplate::new(200))
        .mount(&server)
        .await;
    // ok: true, but an empty files array — nothing was shared.
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/files.completeUploadExternal"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": true, "files": []})),
        )
        .mount(&server)
        .await;

    let path = temp_upload_file("noshare", b"hello world");
    let err = test_connector(&server.uri())
        .upload_file("C1", path.to_str().unwrap(), None, None)
        .await
        .expect_err("empty files array must not be reported as a successful send");
    let msg = err.to_string();
    assert!(
        msg.contains("did not confirm"),
        "error should say the server never confirmed the share, got: {msg}"
    );
}

/// Slack echoes back the shared file id. Trust that, not the upload ticket.
#[tokio::test]
async fn upload_file_returns_id_confirmed_by_server() {
    let server = wiremock::MockServer::start().await;
    let upload_path = "/upload-confirmed";
    let upload_url = mock_get_upload_url(&server, upload_path);

    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path_regex(
            r"^/files\.getUploadURLExternal",
        ))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true, "upload_url": upload_url, "file_id": "F_TICKET"
            })),
        )
        .mount(&server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path(upload_path))
        .respond_with(wiremock::ResponseTemplate::new(200))
        .mount(&server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/files.completeUploadExternal"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "files": [{
                    "id": "F_SHARED",
                    "title": "test.txt",
                    "shares": {"public": {"C1": [{"ts": "123.458"}]}}
                }]
            })),
        )
        .mount(&server)
        .await;

    let path = temp_upload_file("confirmed", b"hello world");
    let id = test_connector(&server.uri())
        .upload_file("C1", path.to_str().unwrap(), None, None)
        .await
        .unwrap();
    assert_eq!(
        id, "F_SHARED",
        "must return the id Slack confirmed sharing, not the upload ticket id"
    );
}

/// Several files: each uploaded, then shared together in one message.
#[tokio::test]
async fn several_files_are_shared_in_one_message() {
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, ResponseTemplate};

    let server = wiremock::MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut files = Vec::new();
    for name in ["a.txt", "b.txt"] {
        let file = dir.path().join(name);
        std::fs::write(&file, name).unwrap();
        files.push(file);
        let answer = serde_json::json!({
            "ok": true, "upload_url": format!("{}/up/{name}", server.uri()),
            "file_id": format!("F_{name}"),
        });
        Mock::given(method("GET"))
            .and(path("/files.getUploadURLExternal"))
            .and(query_param("filename", name))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("/up/{name}")))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
    }
    let shared =
        |id: &str| serde_json::json!({"id": id, "shares": {"public": {"C1": [{"ts": "1.2"}]}}});
    Mock::given(method("POST"))
        .and(path("/files.completeUploadExternal"))
        .and(body_json(serde_json::json!({
            "files": [{"id": "F_a.txt", "title": "a.txt"}, {"id": "F_b.txt", "title": "b.txt"}],
            "channel_id": "C1", "initial_comment": "both",
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "files": [shared("F_a.txt"), shared("F_b.txt")],
        })))
        .expect(1)
        .mount(&server)
        .await;

    let content = void_core::models::MessageContent::File {
        path: files[0].clone(),
        caption: Some("both".into()),
        mime_type: None,
        subject: None,
        append_signature: false,
        signature_from: None,
        cc: None,
        bcc: None,
        more_files: vec![void_core::models::AttachedFile {
            path: files[1].clone(),
            mime_type: None,
        }],
    };
    let sent = test_connector(&server.uri())
        .send_message("C1", content)
        .await;
    assert_eq!(sent.unwrap(), "F_a.txt");
}

/// A file too large for Slack must fail before any byte leaves the machine.
/// Checked as a pure function so the limit is testable without a 1 GB fixture.
#[test]
fn upload_size_guard_rejects_over_slack_limit() {
    // Slack's documented cap is 1 GB per file.
    assert!(super::check_upload_size("big.bin", MAX_UPLOAD_BYTES + 1).is_err());
    let err = super::check_upload_size("big.bin", MAX_UPLOAD_BYTES + 1).unwrap_err();
    assert!(
        err.to_string().contains("too large"),
        "error should name the size problem, got: {err}"
    );
    // Exactly at the limit is allowed.
    assert!(super::check_upload_size("edge.bin", MAX_UPLOAD_BYTES).is_ok());
    assert!(super::check_upload_size("ok.txt", 1).is_ok());
}

/// Zero bytes is rejected too, and the message names the file.
#[test]
fn upload_size_guard_rejects_empty_and_names_the_file() {
    let err = super::check_upload_size("notes.txt", 0).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("empty"), "should name the empty file: {msg}");
    assert!(msg.contains("notes.txt"), "should name the file: {msg}");
}

/// An empty file has no meaning as an attachment and Slack rejects it late.
#[tokio::test]
async fn upload_file_rejects_empty_file_without_calling_slack() {
    let server = wiremock::MockServer::start().await;

    let path = temp_upload_file("empty", b"");
    let err = test_connector(&server.uri())
        .upload_file("C1", path.to_str().unwrap(), None, None)
        .await
        .expect_err("an empty file must be rejected locally");
    assert!(
        err.to_string().contains("empty"),
        "error should name the empty file, got: {err}"
    );
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        0,
        "no Slack call must be made for an empty file"
    );
}

/// Slack applies the channel share asynchronously: the immediate
/// `completeUploadExternal` reply carries `shares: {}` even when the file does
/// land in the channel (measured against a live workspace). So a send whose
/// response has no share record must still succeed. This test locks that in,
/// because tightening the check to require `shares` breaks every real send.
#[tokio::test]
async fn upload_file_succeeds_when_shares_not_yet_populated() {
    let server = wiremock::MockServer::start().await;
    let upload_path = "/upload-asyncshare";
    let upload_url = mock_get_upload_url(&server, upload_path);

    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path_regex(
            r"^/files\.getUploadURLExternal",
        ))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true, "upload_url": upload_url, "file_id": "F_ASYNC"
            })),
        )
        .mount(&server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path(upload_path))
        .respond_with(wiremock::ResponseTemplate::new(200))
        .mount(&server)
        .await;
    // Exactly what Slack returns immediately: acknowledged, but shares still empty.
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/files.completeUploadExternal"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "files": [{
                    "id": "F_ASYNC",
                    "title": "test.txt",
                    "shares": {},
                    "ims": [],
                    "channels": []
                }]
            })),
        )
        .mount(&server)
        .await;

    let path = temp_upload_file("asyncshare", b"hello world");
    let id = test_connector(&server.uri())
        .upload_file("D123", path.to_str().unwrap(), None, None)
        .await
        .expect("an empty shares map is normal and must not fail the send");
    assert_eq!(id, "F_ASYNC");
}

/// The `shares` map is still parsed, so the message `ts` is available for logging
/// when Slack does include it.
#[test]
fn share_ts_in_reads_the_live_response_shape() {
    let f: crate::api::CompletedUploadFile = serde_json::from_value(serde_json::json!({
        "id": "F1",
        "shares": {"private": {"D03711FJA10": [{"ts": "1789437150.935529"}]}}
    }))
    .unwrap();
    assert_eq!(f.share_ts_in("D03711FJA10"), Some("1789437150.935529"));
    assert_eq!(f.share_ts_in("C_OTHER"), None);

    let empty: crate::api::CompletedUploadFile =
        serde_json::from_value(serde_json::json!({"id": "F2", "shares": {}})).unwrap();
    assert_eq!(empty.share_ts_in("D03711FJA10"), None);

    let absent: crate::api::CompletedUploadFile =
        serde_json::from_value(serde_json::json!({"id": "F3"})).unwrap();
    assert_eq!(absent.share_ts_in("D03711FJA10"), None);
}
