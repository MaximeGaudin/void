#![cfg(test)]

use super::transport::MAX_RETRIES;
use super::*;
use crate::error::SlackError;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

// -- Happy-path parsing --

#[tokio::test]
async fn conversations_list_parses_two_channels_and_cursor() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/conversations.list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "channels": [
                {"id": "C1", "name": "general", "is_channel": true},
                {"id": "C2", "name": "random", "is_channel": true, "is_private": false}
            ],
            "response_metadata": {"next_cursor": "next123"}
        })))
        .mount(&server)
        .await;

    let api = SlackApiClient::with_base_url("xoxp-test", &server.uri()).unwrap();
    let resp = api.conversations_list(None, 100).await.unwrap();
    assert_eq!(resp.channels.len(), 2);
    assert_eq!(resp.channels[0].id, "C1");
    assert_eq!(resp.channels[0].name.as_deref(), Some("general"));
    assert_eq!(resp.channels[1].id, "C2");
    assert_eq!(
        resp.response_metadata
            .and_then(|m| m.next_cursor)
            .as_deref(),
        Some("next123")
    );
}

#[tokio::test]
async fn conversations_history_parses_threading_and_reactions() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/conversations.history"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "messages": [
                {
                    "type": "message",
                    "ts": "1700000000.000100",
                    "user": "U1",
                    "text": "thread parent",
                    "thread_ts": "1700000000.000100",
                    "reply_count": 2,
                    "reactions": [{"name": "thumbsup", "count": 3, "users": ["U2"]}]
                },
                {
                    "type": "message",
                    "ts": "1700000001.000200",
                    "user": "U2",
                    "text": "standalone"
                }
            ],
            "has_more": false
        })))
        .mount(&server)
        .await;

    let api = SlackApiClient::with_base_url("xoxp-test", &server.uri()).unwrap();
    let resp = api
        .conversations_history("C1", 100, None, None, None)
        .await
        .unwrap();
    assert_eq!(resp.messages.len(), 2);
    let parent = &resp.messages[0];
    assert_eq!(parent.ts, "1700000000.000100");
    assert_eq!(parent.user.as_deref(), Some("U1"));
    assert!(parent.is_thread_parent_with_replies());
    assert_eq!(parent.reply_count, Some(2));
    assert_eq!(parent.reactions.len(), 1);
    assert_eq!(parent.reactions[0].name, "thumbsup");
    assert_eq!(parent.reactions[0].count, 3);
    // Second message is not a thread parent.
    assert!(!resp.messages[1].is_thread_parent_with_replies());
}

#[tokio::test]
async fn auth_test_parses_identity() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/auth.test"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "url": "https://example.slack.com/",
            "team": "Example",
            "user": "alice",
            "team_id": "T1",
            "user_id": "U1"
        })))
        .mount(&server)
        .await;

    let api = SlackApiClient::with_base_url("xoxp-test", &server.uri()).unwrap();
    let resp = api.auth_test().await.unwrap();
    assert_eq!(resp.user.as_deref(), Some("alice"));
    assert_eq!(resp.user_id.as_deref(), Some("U1"));
    assert_eq!(resp.team_id.as_deref(), Some("T1"));
}

// -- Error paths --

/// Realistic 401: `{"ok":false,"error":"invalid_auth"}` -> SlackError::Api.
#[tokio::test]
async fn invalid_auth_surfaces_api_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/auth.test"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": false,
            "error": "invalid_auth"
        })))
        .mount(&server)
        .await;

    let api = SlackApiClient::with_base_url("xoxp-test", &server.uri()).unwrap();
    let err = api.auth_test().await.expect_err("expected error");
    match err {
        SlackError::Api(msg) => assert!(msg.contains("invalid_auth"), "got {msg}"),
        other => panic!("expected Api error, got {other:?}"),
    }
}

/// 429 with `Retry-After: 0` exhausts MAX_RETRIES instantly -> RateLimited.
#[tokio::test]
async fn rate_limited_429_exhausts_retries() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/conversations.list"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
        .mount(&server)
        .await;

    let api = SlackApiClient::with_base_url("xoxp-test", &server.uri()).unwrap();
    let err = api
        .conversations_list(None, 100)
        .await
        .expect_err("expected error");
    match err {
        SlackError::RateLimited(retries, label) => {
            assert_eq!(retries, MAX_RETRIES);
            assert_eq!(label, "conversations.list");
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
}

/// 5xx with `Retry-After: 0` exhausts MAX_RETRIES instantly -> Http error.
#[tokio::test]
async fn server_error_5xx_retries_then_http() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/conversations.list"))
        .respond_with(
            ResponseTemplate::new(503)
                .insert_header("Retry-After", "0")
                .set_body_string("Service Unavailable"),
        )
        .expect(MAX_RETRIES as u64 + 1)
        .mount(&server)
        .await;

    let api = SlackApiClient::with_base_url("xoxp-test", &server.uri()).unwrap();
    let err = api
        .conversations_list(None, 100)
        .await
        .expect_err("expected error");
    assert!(matches!(err, SlackError::Http(_)), "got {err:?}");
}

#[tokio::test]
async fn server_error_5xx_recovers_on_get() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/conversations.list"))
        .respond_with(
            ResponseTemplate::new(503)
                .insert_header("Retry-After", "0")
                .set_body_string("Service Unavailable"),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/conversations.list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "channels": [{"id": "C1", "name": "general", "is_channel": true}]
        })))
        .mount(&server)
        .await;

    let api = SlackApiClient::with_base_url("xoxp-test", &server.uri()).unwrap();
    let resp = api.conversations_list(None, 100).await.unwrap();
    assert_eq!(resp.channels.len(), 1);
    assert_eq!(resp.channels[0].id, "C1");
}

fn post_ok() -> serde_json::Value {
    serde_json::json!({
        "ok": true,
        "channel": "C1",
        "ts": "1700000000.000100"
    })
}

#[tokio::test]
async fn chat_post_message_retries_5xx_then_succeeds() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat.postMessage"))
        .respond_with(
            ResponseTemplate::new(500)
                .insert_header("Retry-After", "0")
                .set_body_string("boom"),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat.postMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(post_ok()))
        .mount(&server)
        .await;

    let api = SlackApiClient::with_base_url("xoxp-test", &server.uri()).unwrap();
    let resp = api.chat_post_message("C1", "hi", None).await.unwrap();
    assert_eq!(resp.ts.as_deref(), Some("1700000000.000100"));
}

fn update_ok() -> serde_json::Value {
    serde_json::json!({
        "ok": true,
        "channel": "C1",
        "ts": "1700000000.000100",
        "text": "updated"
    })
}

#[tokio::test]
async fn chat_update_success() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat.update"))
        .respond_with(ResponseTemplate::new(200).set_body_json(update_ok()))
        .expect(1)
        .mount(&server)
        .await;

    let api = SlackApiClient::with_base_url("xoxp-test", &server.uri()).unwrap();
    let resp = api
        .chat_update("C1", "1700000000.000100", "updated")
        .await
        .unwrap();
    assert_eq!(resp.ts.as_deref(), Some("1700000000.000100"));
    assert_eq!(resp.text.as_deref(), Some("updated"));
}

#[tokio::test]
async fn chat_update_retries_5xx_then_succeeds() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat.update"))
        .respond_with(
            ResponseTemplate::new(500)
                .insert_header("Retry-After", "0")
                .set_body_string("boom"),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat.update"))
        .respond_with(ResponseTemplate::new(200).set_body_json(update_ok()))
        .mount(&server)
        .await;

    let api = SlackApiClient::with_base_url("xoxp-test", &server.uri()).unwrap();
    let resp = api
        .chat_update("C1", "1700000000.000100", "updated")
        .await
        .unwrap();
    assert_eq!(resp.channel.as_deref(), Some("C1"));
}

#[tokio::test]
async fn chat_update_fails_fast_on_message_not_found() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat.update"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": false,
            "error": "message_not_found"
        })))
        .expect(1)
        .mount(&server)
        .await;

    let api = SlackApiClient::with_base_url("xoxp-test", &server.uri()).unwrap();
    let err = api
        .chat_update("C1", "1700000000.000100", "updated")
        .await
        .expect_err("expected error");
    match err {
        SlackError::Api(msg) => assert!(msg.contains("message_not_found"), "got {msg}"),
        other => panic!("expected Api error, got {other:?}"),
    }
}

#[tokio::test]
async fn chat_post_message_retries_internal_error_then_succeeds() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat.postMessage"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Retry-After", "0")
                .set_body_json(serde_json::json!({
                    "ok": false,
                    "error": "internal_error"
                })),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat.postMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(post_ok()))
        .mount(&server)
        .await;

    let api = SlackApiClient::with_base_url("xoxp-test", &server.uri()).unwrap();
    let resp = api.chat_post_message("C1", "hi", None).await.unwrap();
    assert_eq!(resp.channel.as_deref(), Some("C1"));
}

#[tokio::test]
async fn fatal_error_retries_then_api() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat.postMessage"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Retry-After", "0")
                .set_body_json(serde_json::json!({
                    "ok": false,
                    "error": "fatal_error"
                })),
        )
        .expect(MAX_RETRIES as u64 + 1)
        .mount(&server)
        .await;

    let api = SlackApiClient::with_base_url("xoxp-test", &server.uri()).unwrap();
    let err = api
        .chat_post_message("C1", "hi", None)
        .await
        .expect_err("expected error");
    match err {
        SlackError::Api(msg) => assert!(msg.contains("fatal_error"), "got {msg}"),
        other => panic!("expected Api error, got {other:?}"),
    }
}

#[tokio::test]
async fn channel_not_found_fails_fast() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat.postMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": false,
            "error": "channel_not_found"
        })))
        .expect(1)
        .mount(&server)
        .await;

    let api = SlackApiClient::with_base_url("xoxp-test", &server.uri()).unwrap();
    let err = api
        .chat_post_message("C1", "hi", None)
        .await
        .expect_err("expected error");
    match err {
        SlackError::Api(msg) => assert!(msg.contains("channel_not_found"), "got {msg}"),
        other => panic!("expected Api error, got {other:?}"),
    }
}

/// Malformed JSON: `messages` is required (Vec) but absent -> Http decode error.
#[tokio::test]
async fn malformed_history_missing_messages_is_clean_err() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/conversations.history"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "has_more": false
        })))
        .mount(&server)
        .await;

    let api = SlackApiClient::with_base_url("xoxp-test", &server.uri()).unwrap();
    let err = api
        .conversations_history("C1", 100, None, None, None)
        .await
        .expect_err("expected error for missing messages");
    // SLK-16: the error names the missing field.
    assert!(err.to_string().contains("messages"), "got {err:?}");
}

/// SLK-16: one element missing a non-essential field does not discard the
/// whole page.
#[tokio::test]
async fn malformed_reaction_does_not_drop_the_page() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/conversations.history"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "messages": [
                {"ts": "1.1", "text": "a", "reactions": [{"name": "eyes"}]},
                {"ts": "1.2", "text": "b", "files": [{"name": "no-id.png"}]}
            ]
        })))
        .mount(&server)
        .await;
    let api = SlackApiClient::with_base_url("xoxp-test", &server.uri()).unwrap();
    let resp = api
        .conversations_history("C1", 100, None, None, None)
        .await
        .unwrap();
    assert_eq!(resp.messages.len(), 2);
}

#[tokio::test]
async fn search_messages_saved_parses_response() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search.messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "messages": {
                "matches": [
                    {
                        "ts": "1700000000.000100",
                        "channel": {"id": "C1"},
                        "user": "U1",
                        "text": "saved item",
                        "permalink": "https://example.slack.com/archives/C1/p1700000000000100"
                    }
                ],
                "pagination": {"next_cursor": "cursor-2"}
            },
            "response_metadata": {"next_cursor": "cursor-2"}
        })))
        .mount(&server)
        .await;

    let api = SlackApiClient::with_base_url("xoxp-test", &server.uri()).unwrap();
    let resp = api.search_messages_saved(None, None, 20).await.unwrap();
    assert_eq!(resp.messages.matches.len(), 1);
    assert_eq!(resp.messages.matches[0].ts, "1700000000.000100");
    assert_eq!(resp.messages.matches[0].channel.id, "C1");
    assert_eq!(resp.messages.matches[0].text.as_deref(), Some("saved item"));
}

/// SLK-09: a GET whose connection drops before any response is retried.
#[tokio::test]
async fn get_retries_after_dropped_connection() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        // First connection: read the request, then hang up.
        let (mut first, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let _ = first.read(&mut buf).await;
        drop(first);
        // Second connection: answer properly.
        let (mut second, _) = listener.accept().await.unwrap();
        let _ = second.read(&mut buf).await;
        let body = r#"{"ok":true,"members":[{"id":"U1","name":"alice"}]}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        second.write_all(resp.as_bytes()).await.unwrap();
    });

    let api = SlackApiClient::with_base_url("xoxp-test", &format!("http://{addr}")).unwrap();
    let resp = api.users_list(None, 10).await.unwrap();
    assert_eq!(resp.members.len(), 1);
}
