//! Regression tests for defects found by the December 2026 audit
//! (`audit/connectors-google.md`). Each test drives the real connector or
//! client against a wiremock server.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use void_core::connector::Connector;
use void_core::db::Database;
use void_core::models::MessageContent;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::GmailConnector;
use crate::api::GmailApiClient;

/// A Google error envelope, as Gmail really sends it.
fn google_error(code: u16, reason: &str, message: &str) -> ResponseTemplate {
    ResponseTemplate::new(code).set_body_json(serde_json::json!({
        "error": {
            "code": code,
            "message": message,
            "errors": [{"message": message, "domain": "global", "reason": reason}],
            "status": "INVALID_ARGUMENT"
        }
    }))
}

fn connector(server: &MockServer, store: &std::path::Path) -> GmailConnector {
    GmailConnector::new("gmail", None, store, 30).with_api_base_url(&server.uri())
}

fn no_store() -> &'static std::path::Path {
    std::path::Path::new("/nonexistent-void-gmail-test-store")
}

// GML-01: a rejected send must be an error that carries Google's reason.
#[tokio::test]
async fn send_rejected_by_google_is_an_error_with_its_reason() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/messages/send"))
        .respond_with(google_error(400, "invalidArgument", "Invalid To header"))
        .mount(&server)
        .await;

    let api = GmailApiClient::with_base_url("t", &server.uri());
    let err = api.send_message("AAAA").await.expect_err("400 is not a send");
    assert_eq!(err.status(), Some(reqwest::StatusCode::BAD_REQUEST));
    assert!(err.to_string().contains("Invalid To header"), "{err}");

    let c = connector(&server, no_store());
    let err = c
        .send_message("bob@example.com", MessageContent::from_text("hi"))
        .await
        .expect_err("connector must not report success");
    assert!(err.to_string().contains("Invalid To header"), "{err}");
}

// GML-01: a 2xx without an id is not a confirmed send either.
#[tokio::test]
async fn send_answer_without_id_is_an_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/messages/send"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&server)
        .await;
    let c = connector(&server, no_store());
    let err = c
        .send_message("bob@example.com", MessageContent::from_text("hi"))
        .await
        .expect_err("no id, no success");
    assert!(err.to_string().contains("without a message id"), "{err}");
}

// GML-01: profile 401 fails the health check; modify 403 fails mark_read.
#[tokio::test]
async fn profile_401_and_modify_403_are_errors() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(google_error(401, "authError", "Invalid Credentials"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/messages/m1/modify"))
        .respond_with(google_error(403, "forbidden", "Forbidden"))
        .mount(&server)
        .await;

    let api = GmailApiClient::with_base_url("t", &server.uri());
    let err = api.get_profile().await.expect_err("401 is not a profile");
    assert_eq!(err.status(), Some(reqwest::StatusCode::UNAUTHORIZED));

    let c = connector(&server, no_store());
    let health = c.health_check().await.unwrap();
    assert!(!health.ok, "health check must fail on 401: {}", health.message);
    assert!(health.message.contains("Invalid Credentials"));

    assert!(c.mark_read("m1", "t1").await.is_err());
}

// GML-01: initial sync stops at a failing profile and writes nothing.
#[tokio::test]
async fn initial_sync_with_failing_profile_writes_nothing() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(google_error(401, "authError", "Invalid Credentials"))
        .mount(&server)
        .await;
    let db = Database::open_in_memory().unwrap();
    let c = connector(&server, no_store());
    assert!(c.initial_sync(&db).await.is_err());
    assert_eq!(db.get_sync_state("gmail", "history_id").unwrap(), None);
    let requests = server.received_requests().await.unwrap();
    assert!(
        requests.iter().all(|r| r.url.path().ends_with("/profile")),
        "nothing but the profile may be requested"
    );
}

#[allow(dead_code)]
fn decode_raw(body: &[u8]) -> String {
    let json: serde_json::Value = serde_json::from_slice(body).unwrap();
    String::from_utf8(
        URL_SAFE_NO_PAD
            .decode(json["raw"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap()
}

// GML-02: a send is not repeated on a 5xx (Google may have accepted it).
#[tokio::test]
async fn send_is_not_retried_on_503() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/messages/send"))
        .respond_with(ResponseTemplate::new(503).set_body_string("backend error"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/drafts"))
        .respond_with(ResponseTemplate::new(503).set_body_string("backend error"))
        .expect(1)
        .mount(&server)
        .await;
    let api = GmailApiClient::with_base_url("t", &server.uri());
    let err = api.send_message("AAAA").await.expect_err("503");
    assert_eq!(err.status(), Some(reqwest::StatusCode::SERVICE_UNAVAILABLE));
    assert!(api.create_draft("AAAA", None).await.is_err());
}

// GML-02: a send that times out is not repeated, and says the outcome is unknown.
#[tokio::test]
async fn send_timeout_is_not_retried_and_reports_unknown_outcome() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/messages/send"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"id": "late"}))
                .set_delay(std::time::Duration::from_secs(2)),
        )
        .expect(1)
        .mount(&server)
        .await;
    let api = GmailApiClient::with_base_url("t", &server.uri())
        .with_upload_timeout_base(std::time::Duration::from_millis(200));
    let err = api.send_message("AAAA").await.expect_err("timeout");
    assert!(err.to_string().contains("outcome is unknown"), "{err}");
}

// GML-02: a 429 ("not processed") is still retried for a send.
#[tokio::test]
async fn send_is_retried_on_429() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/messages/send"))
        .respond_with(ResponseTemplate::new(429))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/messages/send"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "s1"})))
        .mount(&server)
        .await;
    let api = GmailApiClient::with_base_url("t", &server.uri());
    let sent = api.send_message("AAAA").await.unwrap();
    assert_eq!(sent.id.as_deref(), Some("s1"));
}
