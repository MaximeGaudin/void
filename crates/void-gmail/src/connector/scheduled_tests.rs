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
    let address = gmail.reply_address("m1").await.unwrap();
    assert_eq!(address.as_deref(), Some("list@example.com"));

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
