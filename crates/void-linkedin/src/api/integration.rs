//! HTTP integration tests against a wiremock Unipile API.

use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::UnipileClient;
use crate::error::LinkedInError;

fn test_client(server: &MockServer) -> UnipileClient {
    UnipileClient::with_api_base(&format!("{}/api/v1", server.uri()), "test-api-key")
        .with_retry_policy(void_core::http::RetryPolicy {
            initial_backoff: std::time::Duration::from_millis(1),
            max_backoff: std::time::Duration::from_millis(2),
            ..Default::default()
        })
}

#[tokio::test]
async fn a_rate_limited_get_is_retried() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/accounts/acc-1"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v1/accounts/acc-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "acc-1"})))
        .mount(&server)
        .await;

    let account = test_client(&server).get_account("acc-1").await.unwrap();
    assert_eq!(account.id.as_deref(), Some("acc-1"));
}

#[tokio::test]
async fn a_failed_send_is_not_retried_and_its_body_is_truncated() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/chats/c1/messages"))
        .respond_with(ResponseTemplate::new(503).set_body_string("<p>".repeat(5_000)))
        .expect(1)
        .mount(&server)
        .await;

    let err = test_client(&server)
        .send_message_in_chat("c1", "hi", None, None)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("503"), "{err}");
    assert!(err.len() < 1_000, "not truncated: {} chars", err.len());
}

/// Sending again what was sent would have it received twice.
#[tokio::test]
async fn a_send_fails_only_when_nothing_was_sent() {
    let send = |client: UnipileClient| async move {
        client.send_message_in_chat("c1", "hi", None, None).await
    };
    for body in [
        "cut {",
        "{\"object\": \"MessageSent\", \"text\": \"secret\"}",
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(201).set_body_string(body))
            .mount(&server)
            .await;
        assert!(!send(test_client(&server)).await.unwrap().is_empty());
    }
    for status in [400, 404, 422, 500, 502, 504] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
        let err = send(test_client(&server)).await.unwrap_err();
        let certain = matches!(err, LinkedInError::Rejected(_));
        assert_eq!(certain, status < 500, "{status}: {err:?}");
        assert_eq!(err.to_string().contains("may have been sent"), !certain);
    }
    // Nobody listens there.
    let nowhere = UnipileClient::with_api_base("http://127.0.0.1:1/api/v1", "k");
    let err = send(nowhere).await.unwrap_err();
    assert!(matches!(err, LinkedInError::Connection(_)), "{err:?}");

    // The connection ends once the request was read.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/api/v1", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        use std::io::Read;
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.read(&mut [0; 1024]);
    });
    let err = send(UnipileClient::with_api_base(&base, "k")).await;
    server.join().unwrap();
    let err = err.unwrap_err();
    assert!(matches!(err, LinkedInError::Unconfirmed(_)), "{err:?}");
}

#[tokio::test]
async fn get_account_returns_linked_account() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/accounts/acc-1"))
        .and(header("X-API-KEY", "test-api-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "acc-1",
            "type": "LINKEDIN"
        })))
        .mount(&server)
        .await;

    let client = test_client(&server);
    let account = client.get_account("acc-1").await.unwrap();
    assert_eq!(account.id.as_deref(), Some("acc-1"));
    assert_eq!(account.r#type.as_deref(), Some("LINKEDIN"));
}

#[tokio::test]
async fn get_account_unauthorized_returns_auth_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/accounts/bad"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;

    let client = test_client(&server);
    let err = client.get_account("bad").await.unwrap_err();
    assert!(matches!(err, LinkedInError::Auth(_)));
}

#[tokio::test]
async fn send_message_in_chat_posts_multipart() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/chats/chat-42/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "sent-msg-99"
        })))
        .mount(&server)
        .await;

    let client = test_client(&server);
    let id = client
        .send_message_in_chat("chat-42", "Hello from void", None, None)
        .await
        .unwrap();
    assert_eq!(id, "sent-msg-99");
}

#[tokio::test]
async fn start_new_chat_returns_message_id() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/chats"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "message_id": "new-msg-1"
        })))
        .mount(&server)
        .await;

    let client = test_client(&server);
    let id = client
        .start_new_chat(
            "acc-1",
            "ACoAABFBQBcBtnr0Y6FNrtQpItSVnTX8Sxzl7Jg",
            "Hi!",
            None,
        )
        .await
        .unwrap();
    assert_eq!(id, "new-msg-1");
}

#[tokio::test]
async fn get_user_profile_fetches_by_provider_id() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/users/ACo123"))
        .and(query_param("account_id", "acc-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "provider_id": "ACo123",
            "first_name": "Matthieu",
            "last_name": "Lambda",
            "public_identifier": "matthieulambda"
        })))
        .mount(&server)
        .await;

    let client = test_client(&server);
    let profile = client.get_user_profile("acc-1", "ACo123").await.unwrap();
    assert_eq!(profile.provider_id, "ACo123");
    assert_eq!(profile.first_name.as_deref(), Some("Matthieu"));
}

#[tokio::test]
async fn get_chat_attendee_fetches_attendee() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/chat_attendees/att-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "att-1",
            "name": "Aubin Rioufol",
            "provider_id": "ACoAABFBQBcBtnr0Y6FNrtQpItSVnTX8Sxzl7Jg",
            "profile_url": "https://www.linkedin.com/in/aubin-rioufol"
        })))
        .mount(&server)
        .await;

    let client = test_client(&server);
    let attendee = client.get_chat_attendee("att-1").await.unwrap();
    assert_eq!(attendee.name.as_deref(), Some("Aubin Rioufol"));
}

#[tokio::test]
async fn list_chats_passes_cursor_and_after() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/chats"))
        .and(query_param("account_id", "acc-1"))
        .and(query_param("account_type", "LINKEDIN"))
        .and(query_param("cursor", "page-2"))
        .and(query_param("after", "2026-05-01T00:00:00.000Z"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "object": "ChatList",
            "items": [{ "object": "Chat", "id": "c1" }],
            "cursor": null
        })))
        .mount(&server)
        .await;

    let client = test_client(&server);
    let list = client
        .list_chats(
            "acc-1",
            Some("page-2"),
            Some("2026-05-01T00:00:00.000Z"),
            50,
        )
        .await
        .unwrap();
    assert_eq!(list.items.len(), 1);
    assert_eq!(list.items[0].id, "c1");
}

#[tokio::test]
async fn list_chat_messages_passes_after_filter() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/chats/chat-1/messages"))
        .and(query_param("after", "2026-05-01T00:00:00.000Z"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "object": "MessageList",
            "items": [{ "object": "Message", "id": "m1", "text": "hi", "is_sender": 0 }]
        })))
        .mount(&server)
        .await;

    let client = test_client(&server);
    let list = client
        .list_chat_messages("chat-1", None, Some("2026-05-01T00:00:00.000Z"), 100)
        .await
        .unwrap();
    assert_eq!(list.items.len(), 1);
    assert_eq!(list.items[0].id, "m1");
    assert!(list.items[0].is_syncable());
}

#[tokio::test]
async fn get_account_owner_profile_from_users_me() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/users/me"))
        .and(query_param("account_id", "acc-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "provider_id": "ACoME",
            "public_identifier": "matthieu"
        })))
        .mount(&server)
        .await;

    let client = test_client(&server);
    let owner = client.get_account_owner_profile("acc-1").await.unwrap();
    assert_eq!(owner.provider_id, "ACoME");
}

#[tokio::test]
async fn list_user_posts_encodes_provider_path() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/users/ACoME/posts"))
        .and(query_param("account_id", "acc-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "object": "PostList",
            "items": [{
                "id": "7332661864792854528",
                "social_id": "urn:li:activity:7332661864792854528",
                "text": "Hello",
                "parsed_datetime": "2026-05-26T19:01:02.468Z",
                "comment_counter": 2
            }]
        })))
        .mount(&server)
        .await;

    let client = test_client(&server);
    let list = client
        .list_user_posts("acc-1", "ACoME", None, 50)
        .await
        .unwrap();
    assert_eq!(list.items[0].comment_counter, Some(2));
}

#[tokio::test]
async fn list_post_comments_encodes_social_id() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(
            "/api/v1/posts/urn%3Ali%3Aactivity%3A7332661864792854528/comments",
        ))
        .and(query_param("account_id", "acc-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "object": "CommentList",
            "items": [{
                "id": "c1",
                "text": "Great!",
                "author": "Jane",
                "date": "2026-05-27T10:00:00.000Z"
            }]
        })))
        .mount(&server)
        .await;

    let client = test_client(&server);
    let list = client
        .list_post_comments(
            "acc-1",
            "urn:li:activity:7332661864792854528",
            None,
            None,
            50,
        )
        .await
        .unwrap();
    assert_eq!(list.items[0].id, "c1");
}

#[tokio::test]
async fn send_post_comment_posts_json() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(
            "/api/v1/posts/urn%3Ali%3Aactivity%3A7332661864792854528/comments",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "new-comment-1"
        })))
        .mount(&server)
        .await;

    let client = test_client(&server);
    let id = client
        .send_post_comment(
            "acc-1",
            "urn:li:activity:7332661864792854528",
            "Thanks!",
            Some("parent-c1"),
        )
        .await
        .unwrap();
    assert_eq!(id, "new-comment-1");
}

#[tokio::test]
async fn download_attachment_returns_bytes() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/messages/msg-1/attachments/att-1"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"pdf-bytes"))
        .mount(&server)
        .await;

    let client = test_client(&server);
    let bytes = client.download_attachment("msg-1", "att-1").await.unwrap();
    assert_eq!(bytes, b"pdf-bytes");
}

#[tokio::test]
async fn get_json_rate_limited_returns_connection_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/accounts/acc-1"))
        .respond_with(ResponseTemplate::new(429).set_body_string("rate limited"))
        .mount(&server)
        .await;

    let client = test_client(&server);
    let err = client.get_account("acc-1").await.unwrap_err();
    match err {
        LinkedInError::Connection(msg) => assert!(msg.contains("429"), "msg: {msg}"),
        other => panic!("expected Connection error, got {other:?}"),
    }
}

#[tokio::test]
async fn get_json_server_error_returns_connection_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/accounts/acc-1"))
        .respond_with(ResponseTemplate::new(503).set_body_string("upstream down"))
        .mount(&server)
        .await;

    let client = test_client(&server);
    let err = client.get_account("acc-1").await.unwrap_err();
    match err {
        LinkedInError::Connection(msg) => assert!(msg.contains("503"), "msg: {msg}"),
        other => panic!("expected Connection error, got {other:?}"),
    }
}

#[tokio::test]
async fn get_json_malformed_body_returns_decode_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/accounts/acc-1"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_string("{not valid json"),
        )
        .mount(&server)
        .await;

    let client = test_client(&server);
    let err = client.get_account("acc-1").await.unwrap_err();
    assert!(
        matches!(err, LinkedInError::Decode(_)),
        "expected Decode error, got {err:?}"
    );
}

#[tokio::test]
async fn list_post_comments_unauthorized_returns_auth_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(
            "/api/v1/posts/urn%3Ali%3Aactivity%3A7332661864792854528/comments",
        ))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;

    let client = test_client(&server);
    let err = client
        .list_post_comments(
            "acc-1",
            "urn:li:activity:7332661864792854528",
            None,
            None,
            50,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, LinkedInError::Auth(_)),
        "expected Auth error, got {err:?}"
    );
}

#[tokio::test]
async fn send_post_comment_failure_returns_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(
            "/api/v1/posts/urn%3Ali%3Aactivity%3A7332661864792854528/comments",
        ))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&server)
        .await;

    let client = test_client(&server);
    let err = client
        .send_post_comment(
            "acc-1",
            "urn:li:activity:7332661864792854528",
            "Thanks!",
            None,
        )
        .await
        .unwrap_err();
    match err {
        LinkedInError::Unconfirmed(msg) => assert!(msg.contains("500"), "msg: {msg}"),
        other => panic!("expected Unconfirmed error, got {other:?}"),
    }
}

#[tokio::test]
async fn download_attachment_server_error_returns_media_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/messages/msg-1/attachments/att-1"))
        .respond_with(ResponseTemplate::new(500).set_body_string("server boom"))
        .mount(&server)
        .await;

    let client = test_client(&server);
    let err = client
        .download_attachment("msg-1", "att-1")
        .await
        .unwrap_err();
    match err {
        LinkedInError::Media(msg) => assert!(msg.contains("500"), "msg: {msg}"),
        other => panic!("expected Media error, got {other:?}"),
    }
}
