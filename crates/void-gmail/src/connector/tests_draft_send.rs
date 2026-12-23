//! `users.drafts.send`: what is checked before, and what leaves.

use super::*;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{json, Value};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const DRAFT: &str = "/gmail/v1/users/me/drafts/r-1";
const SEND: &str = "/gmail/v1/users/me/drafts/send";

/// The draft `r-1`, as `format=metadata` (message `m1`) shows it.
async fn mount_draft(server: &MockServer, headers: &[(&str, &str)]) {
    let headers: Vec<Value> = headers
        .iter()
        .map(|(name, value)| json!({"name": name, "value": value}))
        .collect();
    Mock::given(method("GET"))
        .and(path(DRAFT))
        .and(query_param("format", "metadata"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "r-1",
            "message": {"id": "m1", "threadId": "t1", "payload": {"headers": headers}}
        })))
        .mount(server)
        .await;
}

/// Its source, when it is the message `message_id`.
async fn mount_source(server: &MockServer, message_id: &str, source: &str) {
    Mock::given(method("GET"))
        .and(path(DRAFT))
        .and(query_param("format", "raw"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "r-1",
            "message": {"id": message_id, "threadId": "t1", "raw": URL_SAFE_NO_PAD.encode(source)}
        })))
        .mount(server)
        .await;
}

async fn mount_send(server: &MockServer, answer: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path(SEND))
        .respond_with(answer)
        .mount(server)
        .await;
}

fn sent() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "id": "m2", "threadId": "t1", "labelIds": ["SENT"]
    }))
}

/// Bodies of the send requests received.
async fn sends(server: &MockServer) -> Vec<Value> {
    let requests = server.received_requests().await.unwrap();
    let sends = requests.iter().filter(|r| r.url.path() == SEND);
    sends
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

fn connector(server: &MockServer) -> (GmailConnector, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let connector =
        GmailConnector::new("me", None, dir.path(), 60).with_api_base_url(&server.uri());
    (connector, dir)
}

#[tokio::test]
async fn a_draft_is_sent_as_it_is_at_gmail() {
    let server = MockServer::start().await;
    mount_draft(&server, &[("To", "Alice <a@x.com>"), ("Subject", "Hi")]).await;
    mount_send(&server, sent()).await;
    let (gmail, _dir) = connector(&server);

    let draft = gmail.draft_to_send("r-1", Some("m1"), false).await.unwrap();
    assert_eq!(draft.subject.as_deref(), Some("Hi"));
    assert_eq!(draft.shown_recipients, "Alice <a@x.com>");
    assert_eq!(draft.recipients(), None);
    let result = gmail.send_draft(&draft).await.unwrap();
    assert_eq!(
        (result.id.as_str(), result.thread_id.as_deref()),
        ("m2", Some("t1"))
    );
    // The draft itself, not a copy: nothing of it can be lost.
    assert_eq!(sends(&server).await, [json!({"id": "r-1"})]);
}

#[tokio::test]
async fn a_changed_missing_or_unaddressed_draft_is_not_sent() {
    let server = MockServer::start().await;
    mount_draft(&server, &[("To", "a@x.com")]).await;
    let (gmail, _dir) = connector(&server);
    for expected in ["m0", ""] {
        let read = gmail.draft_to_send("r-1", Some(expected), false).await;
        let err = read.unwrap_err().to_string();
        assert!(err.contains("changed") && err.contains("m1"), "{err}");
    }
    let err = gmail.draft_to_send("r-2", None, false).await.unwrap_err();
    assert!(err.to_string().contains("no draft r-2"), "{err}");

    for headers in [
        &[("Subject", "Hi")][..],
        &[("To", ""), ("Cc", "undisclosed-recipients:;")],
    ] {
        let server = MockServer::start().await;
        mount_draft(&server, headers).await;
        let (gmail, _dir) = connector(&server);
        for pin in [false, true] {
            let err = gmail.draft_to_send("r-1", None, pin).await.unwrap_err();
            assert!(err.to_string().contains("no recipient"), "{err}");
        }
    }
}

/// The recipients of a pinned draft are those of the bytes that are sent.
#[tokio::test]
async fn a_pinned_draft_is_sent_with_the_content_that_was_checked() {
    let source = "To: Alice <a@x.com>,\r\n =?utf-8?q?B=C3=A9a?= <b@x.com>\r\n\
                  Cc: \"Doe, John\" <c@x.com>\r\nbcc: Team: d@x.com;\r\nBcc: spy@evil.com\r\n\
                  Subject: Hi\r\n\r\nbody\r\n";
    let server = MockServer::start().await;
    // Gmail gives names decoded: they are shown, never parsed.
    mount_draft(
        &server,
        &[("To", "Alice <a@x.com>, Béa <b@x.com>"), ("Cc", "c@x.com")],
    )
    .await;
    mount_source(&server, "m1", source).await;
    mount_send(&server, sent()).await;
    let (gmail, _dir) = connector(&server);

    let draft = gmail.draft_to_send("r-1", None, true).await.unwrap();
    let expected = ["a@x.com", "b@x.com", "c@x.com", "d@x.com", "spy@evil.com"];
    assert_eq!(draft.recipients().unwrap(), expected);
    gmail.send_draft(&draft).await.unwrap();
    let raw = URL_SAFE_NO_PAD.encode(source);
    let body = json!({"id": "r-1", "message": {"raw": raw, "threadId": "t1"}});
    assert_eq!(sends(&server).await, [body]);
}

#[tokio::test]
async fn a_draft_that_cannot_be_pinned_is_refused() {
    let to = ("To", "a@x.com");
    for (headers, message_id, source, why) in [
        // Changed between the two reads.
        (&[to][..], "m9", "To: a@x.com\r\n\r\n", "was changed"),
        // Gmail knows a Bcc that its source does not show.
        (
            &[to, ("Bcc", "spy@evil.com")],
            "m1",
            "To: a@x.com\r\n\r\n",
            "lacks a Bcc",
        ),
        (
            &[to],
            "m1",
            "To: Doe, Al <a@x.com>\r\n\r\n",
            "in its To header",
        ),
        (&[to], "m1", "To: a@x.com", "cut off"),
    ] {
        let server = MockServer::start().await;
        mount_draft(&server, headers).await;
        mount_source(&server, message_id, source).await;
        let (gmail, _dir) = connector(&server);
        let err = gmail.draft_to_send("r-1", None, true).await.unwrap_err();
        assert!(err.to_string().contains(why), "{source:?}: {err}");
    }
}

#[tokio::test]
async fn a_send_without_an_answer_is_not_repeated() {
    for (status, unknown) in [(503, true), (400, false)] {
        let server = MockServer::start().await;
        mount_draft(&server, &[("To", "a@x.com")]).await;
        mount_send(&server, ResponseTemplate::new(status)).await;
        let (gmail, _dir) = connector(&server);
        let draft = gmail.draft_to_send("r-1", None, false).await.unwrap();
        let err = gmail.send_draft(&draft).await.unwrap_err().to_string();
        assert_eq!(err.contains("may have been sent"), unknown, "{err}");
        assert_eq!(sends(&server).await.len(), 1, "{status}");
    }
}
