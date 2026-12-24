use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use void_core::connector::Connector;
use void_core::models::MessageContent;
use void_core::scheduled::{Outgoing, OutgoingReply, SendFailure};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::GmailConnector;

const LATER: SendFailure = SendFailure::NotSent { retry_in: None };

fn connector(url: &str) -> GmailConnector {
    let store = std::path::Path::new("/nonexistent-void-gmail-test-store");
    GmailConnector::new("gmail", None, store, 30).with_api_base_url(url)
}

fn message<'a>(target: &'a str, address: Option<&'a str>) -> Outgoing<'a> {
    Outgoing {
        target,
        reply: address.map(|address| OutgoingReply {
            in_thread: false,
            address: Some(address),
            quoted: None,
        }),
        content: MessageContent::from_text("hi"),
        mentions: Vec::new(),
    }
}

async fn send_answers(server: &MockServer, response: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/messages/send"))
        .respond_with(response)
        .expect(1)
        .mount(server)
        .await;
}

async fn original(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/m1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "m1", "threadId": "t1", "labelIds": ["INBOX"],
            "payload": {"headers": [
                {"name": "From", "value": "Bob <bob@example.com>"},
                {"name": "Reply-To", "value": "list@example.com"},
                {"name": "Subject", "value": "Hello"},
            ]}
        })))
        .mount(server)
        .await;
}

#[tokio::test]
async fn a_failure_says_whether_the_mail_may_have_left() {
    let cases = [
        (ResponseTemplate::new(500), SendFailure::Unknown),
        (ResponseTemplate::new(400), SendFailure::Refused),
        (
            ResponseTemplate::new(200).set_body_string("not json"),
            SendFailure::Unknown,
        ),
    ];
    for (response, expected) in cases {
        let server = MockServer::start().await;
        send_answers(&server, response).await;
        let gmail = connector(&server.uri());
        let sent = gmail.send_scheduled(message("a@example.com", None)).await;
        let error = sent.unwrap_err();
        assert_eq!(gmail.send_failure(&error), expected, "{error:#}");
    }
    // The original cannot be read: the reply was not made yet.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(501))
        .mount(&server)
        .await;
    let gmail = connector(&server.uri());
    let sent = gmail.send_scheduled(message("m1", Some("a@example.com")));
    assert_eq!(gmail.send_failure(&sent.await.unwrap_err()), LATER);
}

#[tokio::test]
async fn a_reply_goes_to_the_address_that_was_checked() {
    let server = MockServer::start().await;
    original(&server).await;
    send_answers(
        &server,
        ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "r1"})),
    )
    .await;
    let gmail = connector(&server.uri());
    // Not `From`, which the store has: where the reply really goes.
    let target = gmail.reply_target("m1").await.unwrap();
    assert_eq!(target.header(), "list@example.com");

    let sent = gmail.send_scheduled(message("m1", Some("checked@example.com")));
    assert_eq!(sent.await.unwrap(), "r1");
    let requests = server.received_requests().await.unwrap();
    let body: serde_json::Value = requests.last().unwrap().body_json().unwrap();
    let raw = URL_SAFE_NO_PAD.decode(body["raw"].as_str().unwrap());
    let raw = String::from_utf8(raw.unwrap()).unwrap();
    assert!(raw.contains("checked@example.com"), "{raw}");
    assert!(!raw.contains("list@example.com"), "{raw}");
    assert_eq!(body["threadId"], "t1");
}

/// Google's consent page lets the user untick a permission.
#[tokio::test]
async fn the_health_check_warns_about_permissions_that_were_unticked() {
    const PREFIX: &str = "https://www.googleapis.com/auth/";
    let ask = |status: u16, scope: String| async move {
        let server = MockServer::start().await;
        Mock::given(path("/tokeninfo"))
            .respond_with(
                ResponseTemplate::new(status).set_body_json(serde_json::json!({"scope": scope})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"emailAddress": "me@example.com"})),
            )
            .mount(&server)
            .await;
        let health = connector(&server.uri()).health_check().await.unwrap();
        assert!(health.ok, "{}", health.message);
        health.warning
    };
    let warning = ask(200, format!("{PREFIX}gmail.readonly")).await.unwrap();
    assert!(warning.contains("`gmail.send`") && warning.contains("`gmail.modify`"));
    assert!(!warning.contains("gmail.readonly"), "{warning}");
    assert_eq!(ask(200, crate::auth::scopes().into()).await, None);
    assert_eq!(ask(200, crate::auth::MAIL_SCOPE.into()).await, None);
    assert_eq!(ask(500, String::new()).await, None, "Google did not say");
}

#[test]
fn every_scope_asked_at_setup_has_a_purpose() {
    let names = crate::auth::PERMISSIONS.map(|p| p.name);
    let asked = crate::auth::scopes().split_whitespace();
    let asked: Vec<&str> = asked.filter_map(|s| s.rsplit('/').next()).collect();
    assert!(asked.len() == names.len() && asked.iter().all(|s| names.contains(s)));
}
