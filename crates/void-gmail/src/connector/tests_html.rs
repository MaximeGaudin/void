//! `void gmail thread --html` (GH-216): the thread is read from a wiremock
//! server and printed as the command prints it.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{json, Value};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::GmailConnector;
use crate::api::MessageView;

fn part(content_type: &str, bytes: &[u8]) -> Value {
    json!({
        "mimeType": content_type.split(';').next(),
        "filename": "",
        "headers": [{"name": "Content-Type", "value": content_type}],
        "body": {"size": bytes.len(), "data": URL_SAFE_NO_PAD.encode(bytes)}
    })
}

/// A part Gmail does not return with the message.
fn external_part(content_type: &str, attachment_id: &str) -> Value {
    json!({
        "mimeType": content_type.split(';').next(),
        "filename": "",
        "headers": [{"name": "Content-Type", "value": content_type}],
        "body": {"size": 500_000, "attachmentId": attachment_id}
    })
}

fn multipart(kind: &str, parts: Value) -> Value {
    json!({"mimeType": format!("multipart/{kind}"), "filename": "",
           "body": {"size": 0}, "parts": parts})
}

async fn mount_thread(server: &MockServer, payloads: &[Value]) {
    let messages: Vec<Value> = payloads
        .iter()
        .enumerate()
        .map(|(i, p)| json!({"id": format!("m{}", i + 1), "threadId": "t1", "payload": p}))
        .collect();
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/threads/t1"))
        .and(query_param("format", "full"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"id": "t1", "messages": messages})),
        )
        .mount(server)
        .await;
}

async fn mount_attachment(server: &MockServer, message: &str, id: &str, answer: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path(format!(
            "/gmail/v1/users/me/messages/{message}/attachments/{id}"
        )))
        .respond_with(answer)
        .expect(1)
        .mount(server)
        .await;
}

/// The `messages` array of `void gmail thread t1 --html`.
async fn thread_html(server: &MockServer) -> Vec<Value> {
    let dir = tempfile::tempdir().unwrap();
    let c = GmailConnector::new("gmail", None, dir.path(), 30).with_api_base_url(&server.uri());
    let thread = c.get_thread("t1", true).await.unwrap();
    let html = c.thread_html(&thread).await.unwrap();
    let messages = thread.messages.as_deref().unwrap();
    assert_eq!(messages.len(), html.len());
    messages
        .iter()
        .zip(html)
        .map(|(m, h)| serde_json::to_value(MessageView::with_html(m, h)).unwrap())
        .collect()
}

#[tokio::test]
async fn html_of_each_kind_of_message() {
    let server = MockServer::start().await;
    let html = "<html><script>x()</script><p>Été €</p></html>";
    mount_thread(
        &server,
        &[
            part("text/html; charset=utf-8", html.as_bytes()),
            multipart(
                "alternative",
                json!([
                    part("text/plain; charset=utf-8", b"plain"),
                    part("text/html; charset=utf-8", b"<b>rich</b>")
                ]),
            ),
            part("text/html; charset=iso-8859-1", b"<p>caf\xE9</p>"),
            part(
                "text/html; charset=\"windows-1252\"",
                b"<p>5 \x80 \x93ok\x94</p>",
            ),
            part("text/plain; charset=utf-8", b"only text"),
        ],
    )
    .await;
    let out = thread_html(&server).await;
    // As received: nothing is cleaned.
    assert_eq!(out[0]["html"], html);
    assert_eq!(out[1]["html"], "<b>rich</b>");
    assert_eq!(out[1]["body"], "plain");
    assert_eq!(out[2]["html"], "<p>café</p>");
    assert_eq!(out[3]["html"], "<p>5 € “ok”</p>");
    // Present and null, with no error: there is no HTML.
    assert_eq!(out[4].get("html"), Some(&Value::Null));
    assert_eq!(out[4]["body"], "only text");
    for m in &out {
        assert_eq!(m.get("html_error"), None, "{m}");
    }
}

#[tokio::test]
async fn embedded_images_match_the_cid_of_the_html() {
    let server = MockServer::start().await;
    let html = r#"<img src="cid:logo@x"><img src="cid:nameless@x">"#;
    let image = |name: &str, id: &str, headers: Value| {
        json!({"mimeType": "image/png", "filename": name, "headers": headers,
               "body": {"attachmentId": id, "size": 3}})
    };
    mount_thread(
        &server,
        &[multipart(
            "mixed",
            json!([
                multipart(
                    "related",
                    json!([
                        part("text/html; charset=utf-8", html.as_bytes()),
                        image(
                            "logo.png",
                            "A1",
                            json!([
                                {"name": "Content-ID", "value": "<logo@x>"},
                                {"name": "Content-Disposition",
                                 "value": "inline; filename=\"logo.png\""}])
                        ),
                        image(
                            "",
                            "A2",
                            json!([{"name": "Content-ID", "value": "<nameless@x>"}])
                        ),
                    ])
                ),
                image(
                    "photo.png",
                    "A3",
                    json!([{"name": "Content-Disposition",
                            "value": "attachment; filename=\"photo.png\""}])
                ),
            ]),
        )],
    )
    .await;
    let out = thread_html(&server).await;
    assert_eq!(out[0]["html"], html);
    assert_eq!(
        out[0]["attachments"],
        json!([
            {"filename": "logo.png", "mime_type": "image/png", "size": 3,
             "attachment_id": "A1", "content_id": "logo@x", "inline": true},
            {"filename": "", "mime_type": "image/png", "size": 3,
             "attachment_id": "A2", "content_id": "nameless@x", "inline": true},
            {"filename": "photo.png", "mime_type": "image/png", "size": 3,
             "attachment_id": "A3", "content_id": null, "inline": false},
        ])
    );
}

#[tokio::test]
async fn large_html_is_fetched_whole_in_its_charset() {
    let server = MockServer::start().await;
    mount_thread(
        &server,
        &[multipart(
            "alternative",
            json!([
                part("text/plain", b"short"),
                external_part("text/html; charset=iso-8859-1", "BIG")
            ]),
        )],
    )
    .await;
    let mut bytes = b"<p>".to_vec();
    bytes.extend(std::iter::repeat_n(0xE9, 500_000));
    bytes.extend(b"</p>");
    mount_attachment(
        &server,
        "m1",
        "BIG",
        ResponseTemplate::new(200)
            .set_body_json(json!({"size": bytes.len(), "data": URL_SAFE_NO_PAD.encode(&bytes)})),
    )
    .await;
    let out = thread_html(&server).await;
    let expected = format!("<p>{}</p>", "é".repeat(500_000));
    assert!(out[0]["html"] == expected.as_str(), "incomplete HTML");
    // The body part is not listed as a file.
    assert_eq!(out[0]["attachments"], json!([]));
}

#[tokio::test]
async fn unreadable_html_does_not_fail_the_thread() {
    let server = MockServer::start().await;
    mount_thread(
        &server,
        &[
            part("text/html", b"<p>one</p>"),
            multipart(
                "alternative",
                json!([
                    part("text/plain", b"two"),
                    external_part("text/html", "GONE")
                ]),
            ),
            part("text/plain", b"three"),
        ],
    )
    .await;
    mount_attachment(
        &server,
        "m2",
        "GONE",
        ResponseTemplate::new(404).set_body_json(json!({"error": {
            "code": 404, "message": "Requested entity was not found.",
            "errors": [{"reason": "notFound"}]}})),
    )
    .await;
    let out = thread_html(&server).await;
    assert_eq!(out.len(), 3);
    assert_eq!(out[0]["html"], "<p>one</p>");
    assert_eq!(out[1]["html"], Value::Null);
    assert_eq!(out[1]["body"], "two");
    let error = out[1]["html_error"].as_str().unwrap();
    assert!(error.contains("not found"), "{error}");
    assert_eq!(out[2]["html"], Value::Null);
    assert_eq!(out[2].get("html_error"), None);
}
