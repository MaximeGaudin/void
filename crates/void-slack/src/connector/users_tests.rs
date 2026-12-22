//! Tests for the shared Slack user directory.

use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use void_core::db::Database;

use super::sync_tests::{seed_message, test_connector};

/// SLK-12: a live message from a user missing from the directory triggers
/// one `users.info` call and is stored with the real name.
#[tokio::test]
async fn unknown_sender_is_resolved_with_users_info() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users.info"))
        .and(query_param("user", "U9"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "user": {"id": "U9", "name": "zed", "real_name": "Zed Real", "profile": {"display_name": ""}}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", "1741700000.000100");
    let connector = test_connector(&server.uri());
    for ts in ["1741700001.000100", "1741700002.000100"] {
        let payload = serde_json::json!({
            "event": {"type": "message", "channel": "C1", "user": "U9", "text": "hi", "ts": ts}
        });
        connector.handle_socket_event(&payload, &db).await;
    }
    let msg = db
        .get_message("test-slack-C1-1741700002.000100")
        .unwrap()
        .unwrap();
    assert_eq!(msg.sender_name.as_deref(), Some("Zed Real"));
}

/// SLK-12: a failed first crawl does not leave the directory empty for
/// good; the next call crawls again and fills it.
#[tokio::test]
async fn failed_user_crawl_is_retried() {
    let server = MockServer::start().await;
    let failing = Mock::given(method("GET"))
        .and(path("/users.list"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": false, "error": "invalid_auth"})),
        )
        .mount_as_scoped(&server)
        .await;
    let connector = test_connector(&server.uri());
    assert!(connector.users().await.is_empty());
    drop(failing);

    Mock::given(method("GET"))
        .and(path("/users.list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "members": [{"id": "U1", "name": "alice", "real_name": "Alice"}]
        })))
        .expect(1)
        .mount(&server)
        .await;
    assert_eq!(connector.users().await.get("U1").unwrap().name, "Alice");
    // Loaded: no further crawl.
    assert_eq!(connector.users().await.len(), 1);
}

/// SLK-12: `user_change` events update the directory.
#[tokio::test]
async fn user_change_event_updates_directory() {
    let connector = test_connector("http://127.0.0.1:9");
    let db = Database::open_in_memory().unwrap();
    let payload = serde_json::json!({
        "event": {"type": "user_change", "user": {"id": "U5", "name": "bob", "real_name": "Bob New"}}
    });
    connector.handle_socket_event(&payload, &db).await;
    assert_eq!(connector.lookup_user("U5").await.unwrap().name, "Bob New");
}
