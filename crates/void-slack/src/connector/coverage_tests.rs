//! Tests for paths the audit found uncovered: the live event handler, the
//! Socket Mode ack, the grouping helper, response parsing, reply ids,
//! upload channel resolution and the config-token reload.

use std::time::Duration;

use wiremock::matchers::{body_string_contains, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use void_core::connector::Connector;
use void_core::db::Database;
use void_core::models::{Message, MessageContent};

use super::mapping::assign_time_window_context;
use super::socket_tests::{mount_connections_open, start_ws_server};
use super::sync_tests::{channel_json, mount_users_and_channels, seed_message, test_connector};
use super::SlackConnector;

fn event(ev: serde_json::Value) -> serde_json::Value {
    serde_json::json!({ "event": ev })
}

#[tokio::test]
async fn thread_reply_from_socket_links_to_parent() {
    let connector = test_connector("http://127.0.0.1:9");
    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", "1741700000.000100");
    connector
        .handle_socket_event(
            &event(
                serde_json::json!({"type": "message", "channel": "C1", "user": "",
                "ts": "1741700100.000100", "thread_ts": "1741700000.000100", "text": "reply"}),
            ),
            &db,
        )
        .await;
    let m = db
        .get_message("test-slack-C1-1741700100.000100")
        .unwrap()
        .unwrap();
    assert_eq!(
        m.reply_to_id.as_deref(),
        Some("test-slack-C1-1741700000.000100")
    );
    assert_eq!(
        m.context_id.as_deref(),
        Some("test-slack-thread-1741700000.000100")
    );
}

#[tokio::test]
async fn unknown_channel_is_fetched_with_conversations_info() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/conversations.info"))
        .and(query_param("channel", "C77"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"ok": true, "channel": channel_json("C77", "fresh")}),
        ))
        .expect(1)
        .mount(&server)
        .await;
    let connector = test_connector(&server.uri());
    let db = Database::open_in_memory().unwrap();
    for ts in ["1741700000.000100", "1741700001.000100"] {
        connector
            .handle_socket_event(
                &event(serde_json::json!({"type": "message", "channel": "C77", "user": "", "ts": ts, "text": "x"})),
                &db,
            )
            .await;
    }
    let conv = db.get_conversation("test-slack-C77").unwrap().unwrap();
    assert_eq!(conv.name.as_deref(), Some("fresh"));
    assert!(db
        .get_message("test-slack-C77-1741700001.000100")
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn channel_events_and_bot_messages_are_ignored() {
    let connector = test_connector("http://127.0.0.1:9");
    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", "1741700000.000100");
    for subtype in ["channel_join", "bot_message", "channel_topic"] {
        connector
            .handle_socket_event(
                &event(
                    serde_json::json!({"type": "message", "subtype": subtype, "channel": "C1",
                    "user": "", "ts": "1741700500.000100", "text": "x"}),
                ),
                &db,
            )
            .await;
    }
    assert!(db
        .get_message("test-slack-C1-1741700500.000100")
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn duplicate_delivery_is_not_a_new_message() {
    let connector = test_connector("http://127.0.0.1:9");
    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", "1741700000.000100");
    let ev = event(
        serde_json::json!({"type": "message", "channel": "C1", "user": "",
        "ts": "1741700100.000100", "text": "once"}),
    );
    connector.handle_socket_event(&ev, &db).await;
    connector.handle_socket_event(&ev, &db).await;
    let stored = db
        .get_message("test-slack-C1-1741700100.000100")
        .unwrap()
        .unwrap();
    // A third write of the same row reports "not new" (no hook).
    assert!(!db.upsert_message(&stored).unwrap());
}

/// Socket Mode acks each envelope with its own `envelope_id`.
#[tokio::test]
async fn envelopes_are_acked_with_their_id() {
    let server = MockServer::start().await;
    mount_users_and_channels(&server, vec![]).await;
    let ws = start_ws_server(|_| {
        vec![
            r#"{"type":"hello"}"#.to_string(),
            r#"{"type":"events_api","envelope_id":"env-42","payload":{"event":{"type":"reaction_added"}}}"#
                .to_string(),
        ]
    })
    .await;
    mount_connections_open(&server, &ws.url).await;
    let received = ws.received.clone();
    let connector = test_connector(&server.uri());
    let db = Database::open_in_memory().unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    let check = async {
        for _ in 0..50 {
            if !received.lock().await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        cancel.cancel();
    };
    let (result, ()) = tokio::join!(connector.run_socket_mode(&db, &cancel), check);
    result.unwrap();
    let acks = received.lock().await.clone();
    let ack: serde_json::Value = serde_json::from_str(&acks[0]).unwrap();
    assert_eq!(ack["envelope_id"], "env-42");
}

fn msg(ts: i64, thread: bool) -> Message {
    Message {
        id: format!("c-{ts}"),
        conversation_id: "c-C1".into(),
        connection_id: "c".into(),
        connector: "slack".into(),
        external_id: ts.to_string(),
        sender: "U".into(),
        sender_name: None,
        sender_avatar_url: None,
        body: None,
        timestamp: ts,
        synced_at: None,
        is_archived: false,
        is_saved: false,
        reply_to_id: None,
        media_type: None,
        metadata: None,
        context_id: thread.then(|| "c-thread-1".to_string()),
        context: None,
        is_from_me: None,
        is_read: None,
        mentions: None,
    }
}

#[test]
fn time_window_groups_by_hour_and_breaks_on_threads() {
    let mut batch = vec![
        msg(1000, false),
        msg(2000, false),
        msg(9000, false),
        msg(9100, true),
        msg(9200, false),
    ];
    assign_time_window_context(&mut batch, "c", "C1", None, |_| None);
    let ctx: Vec<_> = batch
        .iter()
        .map(|m| m.context_id.clone().unwrap())
        .collect();
    assert_eq!(ctx[0], ctx[1]);
    assert_ne!(ctx[1], ctx[2]);
    assert_eq!(ctx[3], "c-thread-1");
    assert_ne!(ctx[4], ctx[2], "a thread message breaks the group");
}

#[test]
fn time_window_extends_the_seed_and_keeps_stored_groups() {
    let mut batch = vec![msg(1000, false), msg(1100, false)];
    assign_time_window_context(
        &mut batch,
        "c",
        "C1",
        Some(("c-group-C1-500".into(), 500)),
        |m| (m.timestamp == 1100).then(|| "c-group-C1-stored".to_string()),
    );
    assert_eq!(batch[0].context_id.as_deref(), Some("c-group-C1-500"));
    assert_eq!(batch[1].context_id.as_deref(), Some("c-group-C1-stored"));
}

#[tokio::test]
async fn non_json_body_is_a_clean_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users.list"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<html>maintenance</html>"))
        .mount(&server)
        .await;
    let api = crate::api::SlackApiClient::with_base_url("t", &server.uri()).unwrap();
    assert!(api.users_list(None, 10).await.is_err());
}

#[tokio::test]
async fn reply_rejects_ids_without_channel() {
    let connector = test_connector("http://127.0.0.1:9");
    let err = connector
        .reply("1741700000.000100", MessageContent::from_text("x"), false)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("channel_id:ts"));
}

#[tokio::test]
async fn reply_in_thread_posts_with_thread_ts() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat.postMessage"))
        .and(body_string_contains("\"thread_ts\":\"1741700000.000100\""))
        .and(body_string_contains("\"channel\":\"C1\""))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true, "ts": "9.9"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let ts = test_connector(&server.uri())
        .reply("C1:1741700000.000100", MessageContent::from_text("x"), true)
        .await
        .unwrap();
    assert_eq!(ts, "9.9");
}

#[tokio::test]
async fn upload_target_resolution() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/conversations.open"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": true, "channel": {"id": "D9"}})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/conversations.list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"ok": true, "channels": [channel_json("C5", "general")]}),
        ))
        .mount(&server)
        .await;
    let c = test_connector(&server.uri());
    assert_eq!(c.resolve_channel_for_file("U123").await.unwrap(), "D9");
    assert_eq!(c.resolve_channel_for_file("U1,U2").await.unwrap(), "D9");
    assert_eq!(c.resolve_channel_for_file("#general").await.unwrap(), "C5");
    assert_eq!(c.resolve_channel_for_file("C42").await.unwrap(), "C42");
}

/// On `invalid_refresh_token` the token is reloaded from config.toml (where
/// another process may have saved a newer one) and the check retried.
#[tokio::test]
async fn invalid_refresh_token_reloads_from_config_and_retries() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/tooling.tokens.rotate"))
        .and(body_string_contains("refresh_token=xoxe-stale"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": false, "error": "invalid_refresh_token"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/tooling.tokens.rotate"))
        .and(body_string_contains("refresh_token=xoxe-fresh"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "token": "xoxe.xoxp-access", "refresh_token": "xoxe-next"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/apps.manifest.export"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": true, "manifest": {"settings": {}}})),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/apps.manifest.update"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok": true})))
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.toml");
    let write_config = |token: &str| {
        std::fs::write(
            &config_path,
            format!(
                "[[connections]]\nid = \"test-slack\"\ntype = \"slack\"\napp_token = \"x\"\nuser_token = \"y\"\napp_id = \"A1\"\nconfig_refresh_token = \"{token}\"\n"
            ),
        )
        .unwrap();
    };
    write_config("xoxe-stale");
    let mut connector = SlackConnector::new(
        "test-slack",
        "y",
        "x",
        Some("A1"),
        Some("xoxe-stale"),
        dir.path(),
        Some(&config_path),
    )
    .unwrap();
    connector.manifest_base_url = server.uri();

    // Another process already rotated and saved a newer token: the stale
    // one in memory is rejected, the check reloads config.toml and retries.
    write_config("xoxe-fresh");
    connector.run_event_subscription_check().await.unwrap();
    assert_eq!(
        connector.config_refresh_token.lock().unwrap().as_deref(),
        Some("xoxe-next")
    );
}
