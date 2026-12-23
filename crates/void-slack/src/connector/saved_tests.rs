//! Saved-for-later sync: pagination and partial failures.

use wiremock::matchers::{method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};

use void_core::db::Database;

use super::sync_tests::{seed_message, test_connector};

fn page(ts: &[&str], extra: serde_json::Value) -> serde_json::Value {
    let matches: Vec<_> = ts
        .iter()
        .map(|t| serde_json::json!({"ts": t, "channel": {"id": "C1"}}))
        .collect();
    let mut body = serde_json::json!({"ok": true, "messages": {"matches": matches}});
    if let serde_json::Value::Object(map) = extra {
        for (k, v) in map {
            if k == "paging" || k == "pagination" {
                body["messages"][k] = v;
            } else {
                body[k] = v;
            }
        }
    }
    body
}

async fn mount_users(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/users.list"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": true, "members": []})),
        )
        .mount(server)
        .await;
}

fn is_saved(db: &Database, ts: &str) -> bool {
    db.get_message(&format!("test-slack-C1-{ts}"))
        .unwrap()
        .unwrap()
        .is_saved
}

/// SLK-07: cursor pagination is opted into with `cursor=*`, and items of
/// every page are marked saved.
#[tokio::test]
async fn saved_sync_follows_cursor_pages() {
    let server = MockServer::start().await;
    mount_users(&server).await;
    Mock::given(method("GET"))
        .and(path("/search.messages"))
        .and(query_param("cursor", "*"))
        .respond_with(ResponseTemplate::new(200).set_body_json(page(
            &["1741700001.000100"],
            serde_json::json!({"response_metadata": {"next_cursor": "c2"}}),
        )))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/search.messages"))
        .and(query_param("cursor", "c2"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(page(&["1741700002.000100"], serde_json::json!({}))),
        )
        .expect(1)
        .mount(&server)
        .await;

    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", "1741700001.000100");
    seed_message(&db, "C1", "1741700002.000100");
    test_connector(&server.uri()).sync_saved(&db).await.unwrap();
    assert!(is_saved(&db, "1741700001.000100"));
    assert!(is_saved(&db, "1741700002.000100"));
}

/// SLK-07: if Slack answers in page mode, the next pages are requested
/// with `page=N`.
#[tokio::test]
async fn saved_sync_follows_page_numbers() {
    let server = MockServer::start().await;
    mount_users(&server).await;
    Mock::given(method("GET"))
        .and(path("/search.messages"))
        .and(query_param_is_missing("page"))
        .respond_with(ResponseTemplate::new(200).set_body_json(page(
            &["1741700001.000100"],
            serde_json::json!({"paging": {"page": 1, "pages": 2}}),
        )))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/search.messages"))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(page(
            &["1741700002.000100"],
            serde_json::json!({"paging": {"page": 2, "pages": 2}}),
        )))
        .expect(1)
        .mount(&server)
        .await;

    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", "1741700001.000100");
    seed_message(&db, "C1", "1741700002.000100");
    test_connector(&server.uri()).sync_saved(&db).await.unwrap();
    assert!(is_saved(&db, "1741700002.000100"));
}

/// SLK-07: a crawl that fails on page 2 does not un-save items that were
/// saved before (they may be on the page that failed).
#[tokio::test]
async fn partial_saved_crawl_does_not_unsave() {
    let server = MockServer::start().await;
    mount_users(&server).await;
    Mock::given(method("GET"))
        .and(path("/search.messages"))
        .and(query_param("cursor", "*"))
        .respond_with(ResponseTemplate::new(200).set_body_json(page(
            &["1741700001.000100"],
            serde_json::json!({"response_metadata": {"next_cursor": "c2"}}),
        )))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/search.messages"))
        .and(query_param("cursor", "c2"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": false, "error": "invalid_cursor"})),
        )
        .mount(&server)
        .await;

    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", "1741700001.000100");
    seed_message(&db, "C1", "1741700002.000100");
    let mut earlier: std::collections::HashSet<String> = Default::default();
    earlier.insert("C1:1741700002.000100".into());
    db.reconcile_saved("test-slack", "slack", &earlier).unwrap();

    test_connector(&server.uri()).sync_saved(&db).await.unwrap();
    assert!(is_saved(&db, "1741700001.000100"));
    assert!(is_saved(&db, "1741700002.000100"), "must stay saved");
}

async fn mount_reply_only(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/conversations.history"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": true, "messages": []})),
        )
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/conversations.replies"))
        .and(query_param("ts", "1741700009.000100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "messages": [
                {"ts": "1741700000.000100", "thread_ts": "1741700000.000100", "user": "U1", "text": "parent"},
                {"ts": "1741700009.000100", "thread_ts": "1741700000.000100", "user": "U1", "text": "the reply"}
            ]
        })))
        .expect(1)
        .mount(server)
        .await;
}

/// SLK-08: a thread reply is found through `conversations.replies` when
/// channel history does not contain it.
#[tokio::test]
async fn single_message_falls_back_to_replies() {
    let server = MockServer::start().await;
    mount_reply_only(&server).await;
    let api = crate::api::SlackApiClient::with_base_url("t", &server.uri()).unwrap();
    let msg = api
        .get_single_message("C1", "1741700009.000100")
        .await
        .unwrap()
        .expect("reply found");
    assert_eq!(msg.text.as_deref(), Some("the reply"));
}

/// SLK-08: forwarding a thread reply works.
#[tokio::test]
async fn forward_of_thread_reply_succeeds() {
    use void_core::connector::Connector;

    let server = MockServer::start().await;
    mount_reply_only(&server).await;
    Mock::given(method("GET"))
        .and(path("/users.info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "user": {"id": "U1", "name": "alice"}
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat.postMessage"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": true, "ts": "1741709999.000100"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let ts = test_connector(&server.uri())
        .forward(
            "1741700009.000100",
            "C1",
            "C2",
            void_core::connector::ForwardOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(ts, "1741709999.000100");
}
