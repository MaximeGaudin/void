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
    let err = api
        .send_message("AAAA")
        .await
        .expect_err("400 is not a send");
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
        .and(path("/gmail/v1/users/me/messages/batchModify"))
        .respond_with(google_error(403, "forbidden", "Forbidden"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/threads/t1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "t1", "messages": [{"id": "m1", "internalDate": "1000"}]})))
        .mount(&server)
        .await;

    let api = GmailApiClient::with_base_url("t", &server.uri());
    let err = api.get_profile().await.expect_err("401 is not a profile");
    assert_eq!(err.status(), Some(reqwest::StatusCode::UNAUTHORIZED));

    let c = connector(&server, no_store());
    let health = c.health_check().await.unwrap();
    assert!(
        !health.ok,
        "health check must fail on 401: {}",
        health.message
    );
    assert!(health.message.contains("Invalid Credentials"));

    let request = void_core::read_state::ReadRequest {
        conversation_external_id: "t1".into(),
        external_id: "m1".into(),
        timestamp: 1,
        messages: vec![],
    };
    let err = c.mark_read(&request).await.unwrap_err();
    assert!(err.to_string().contains("Forbidden"), "{err}");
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

fn long_body() -> String {
    URL_SAFE_NO_PAD.encode("x".repeat(300))
}

fn msg_json(
    id: &str,
    labels: &[&str],
    from: &str,
    extra_headers: serde_json::Value,
) -> serde_json::Value {
    let mut headers = vec![
        serde_json::json!({"name": "From", "value": from}),
        serde_json::json!({"name": "To", "value": "me@example.com"}),
        serde_json::json!({"name": "Subject", "value": "Quote"}),
        serde_json::json!({"name": "Message-ID", "value": format!("<{id}@mail>")}),
    ];
    headers.extend(extra_headers.as_array().cloned().unwrap_or_default());
    serde_json::json!({
        "id": id, "threadId": "t1", "snippet": "s", "internalDate": "1741700000000",
        "labelIds": labels,
        "payload": {"mimeType": "text/plain", "headers": headers,
                    "body": {"data": long_body(), "size": 300}}
    })
}

async fn mount_message(server: &MockServer, id: &str, body: serde_json::Value) {
    Mock::given(method("GET"))
        .and(path(format!("/gmail/v1/users/me/messages/{id}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

// GML-03: a thread whose own reply was never stored is read from the API.
#[tokio::test]
async fn stored_thread_missing_own_reply_is_read_live() {
    use wiremock::matchers::query_param;
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(&dir.path().join("void.db")).unwrap();
    db.set_sync_state("gmail", "history_id", "100").unwrap();
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/history"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "history": [{"messagesAdded": [
                {"message": {"id": "m1", "threadId": "t1"}},
                {"message": {"id": "m2", "threadId": "t1"}},
                {"message": {"id": "m3", "threadId": "t1"}}]}],
            "historyId": "200"})))
        .mount(&server)
        .await;
    let client = "Client <client@example.com>";
    let m1 = msg_json("m1", &["INBOX"], client, serde_json::json!([]));
    let m2 = msg_json(
        "m2",
        &["SENT"],
        "Me <me@example.com>",
        serde_json::json!([]),
    );
    let m3 = msg_json("m3", &["INBOX", "IMPORTANT"], client, serde_json::json!([]));
    mount_message(&server, "m1", m1.clone()).await;
    mount_message(&server, "m2", m2.clone()).await;
    mount_message(&server, "m3", m3.clone()).await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/threads/t1"))
        .and(query_param("format", "minimal"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "t1", "messages": [
                {"id": "m1", "labelIds": ["INBOX"]},
                {"id": "m2", "labelIds": ["SENT"]},
                {"id": "m3", "labelIds": ["INBOX", "IMPORTANT"]}]})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/threads/t1"))
        .and(query_param("format", "full"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "t1", "messages": [m1, m2, m3]})))
        .mount(&server)
        .await;

    let c = connector(&server, dir.path());
    c.incremental_sync(&db).await.unwrap();
    let thread = c.get_thread("t1", false).await.unwrap();
    let ids: Vec<_> = thread
        .messages
        .unwrap()
        .into_iter()
        .filter_map(|m| m.id)
        .collect();
    assert_eq!(ids, ["m1", "m2", "m3"]);
}

/// `void messages --thread --live`: the answers of the account, which sync does
/// not store, are added as history. What is in the inbox is the sync's.
#[tokio::test]
async fn a_thread_read_again_stores_what_never_was_in_the_inbox() {
    use void_core::connector::FetchedThread;
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(&dir.path().join("void.db")).unwrap();
    let c = connector(&server, dir.path());
    let client = "Client <client@example.com>";
    let me = "Me <me@example.com>";
    let none = || serde_json::json!([]);
    let m1 = msg_json("m1", &["INBOX"], client, none());
    c.store_message(&db, &serde_json::from_value(m1.clone()).unwrap())
        .unwrap();
    let before = db.get_conversation("gmail-t1").unwrap().unwrap();
    let mut answer = msg_json("m2", &["SENT"], me, none());
    answer["internalDate"] = serde_json::json!("1741600000000");
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/threads/t1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "id": "t1", "messages": [
            m1,
            answer,
            msg_json("m3", &["DRAFT"], me, none()),
            msg_json("m4", &["TRASH"], client, none()),
            msg_json("m5", &["INBOX", "UNREAD"], client, none()),
        ]})))
        .mount(&server)
        .await;

    let stored = db.get_message_exact("gmail-m1").unwrap().unwrap();
    let done = c.fetch_thread(&db, &stored).await.unwrap();
    assert_eq!(
        done,
        FetchedThread {
            stored: 1,
            left_to_sync: 1
        }
    );
    let answer = db.get_message_exact("gmail-m2").unwrap().unwrap();
    assert!(answer.is_archived);
    assert_eq!(answer.metadata.unwrap()["is_from_me"], true);
    for id in ["gmail-m3", "gmail-m4", "gmail-m5"] {
        assert!(db.get_message_exact(id).unwrap().is_none(), "{id}");
    }
    assert!(
        !db.get_message_exact("gmail-m1")
            .unwrap()
            .unwrap()
            .is_archived
    );
    let after = db.get_conversation("gmail-t1").unwrap().unwrap();
    assert_eq!(after.last_message_at, before.last_message_at);
}

// GML-03: a complete stored thread is served from the store with Gmail's labels.
#[tokio::test]
async fn complete_stored_thread_keeps_real_labels() {
    use wiremock::matchers::query_param;
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(&dir.path().join("void.db")).unwrap();
    let c = connector(&server, dir.path());
    let m1: crate::api::GmailMessage = serde_json::from_value(msg_json(
        "m1",
        &["INBOX", "UNREAD"],
        "Client <client@example.com>",
        serde_json::json!([]),
    ))
    .unwrap();
    c.store_message(&db, &m1).unwrap();
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/threads/t1"))
        .and(query_param("format", "minimal"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "t1", "messages": [{"id": "m1", "labelIds": ["INBOX", "UNREAD"]}]})))
        .expect(1)
        .mount(&server)
        .await;
    let thread = c.get_thread("t1", false).await.unwrap();
    let msgs = thread.messages.unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(
        msgs[0].label_ids.as_deref(),
        Some(&["INBOX".to_string(), "UNREAD".to_string()][..])
    );
}

// GML-05: a line break in Subject / In-Reply-To / References cannot add headers.
#[test]
fn header_values_with_line_breaks_are_rejected() {
    use super::compose::{
        compose_rfc2822, compose_rfc2822_with_attachments, ComposeRecipients, OutgoingAttachment,
    };
    let inject = "Hello\r\nBcc: evil@evil.com";
    let err = compose_rfc2822("alice@example.com", inject, "body", None, None).unwrap_err();
    assert!(err.to_string().contains("Subject"), "{err}");
    assert!(compose_rfc2822(
        "alice@example.com",
        "S",
        "b",
        Some("<a@b>\r\nBcc: e@e"),
        None
    )
    .is_err());
    assert!(compose_rfc2822("alice@example.com", "S", "b", None, Some("<a@b>\nBcc: e@e")).is_err());

    let att = |mime: &str, name: &str| OutgoingAttachment {
        filename: name.into(),
        mime_type: mime.into(),
        data: b"x".to_vec(),
    };
    let to = ComposeRecipients::to_only("alice@example.com");
    assert!(compose_rfc2822_with_attachments(
        to,
        inject,
        "b",
        &[att("text/plain", "a.txt")],
        None,
        None
    )
    .is_err());
    assert!(compose_rfc2822_with_attachments(
        to,
        "S",
        "b",
        &[att("text/plain\r\nBcc: e@e", "a.txt")],
        None,
        None
    )
    .is_err());
    let raw = compose_rfc2822_with_attachments(
        to,
        "S",
        "b",
        &[att("text/plain", "a\r\nBcc: e@e\t.txt")],
        None,
        None,
    )
    .unwrap();
    assert!(!raw.contains("\r\nBcc:"), "{raw}");
    // Ordinary values still pass, non-ASCII subjects are encoded.
    let raw = compose_rfc2822(
        "alice@example.com",
        "Réunion",
        "b",
        Some("<a@b>"),
        Some("<z@y> <a@b>"),
    )
    .unwrap();
    assert!(raw.contains("Subject: =?UTF-8?B?"));
    assert!(raw.contains("In-Reply-To: <a@b>\r\n"));
}

/// Decoded content of every base64 MIME part whose headers contain `ctype`.
fn mime_parts(raw: &str, ctype: &str) -> Vec<String> {
    use base64::engine::general_purpose::STANDARD;
    raw.split("\r\n--")
        .filter_map(|chunk| {
            let (head, body) = chunk.split_once("\r\n\r\n")?;
            if !head.contains(ctype) || !head.contains("base64") {
                return None;
            }
            let b64: String = body.lines().take_while(|l| !l.starts_with("--")).collect();
            String::from_utf8(STANDARD.decode(b64.trim()).ok()?).ok()
        })
        .collect()
}

// GML-06: plain text goes out as text/plain plus an escaped HTML copy.
#[test]
fn plain_text_body_is_sent_as_text_and_escaped_html() {
    use super::compose::compose_rfc2822;
    let body = "Ask Jean <jean@example.com> if a < b && c > d\nThanks";
    let raw = compose_rfc2822("alice@example.com", "S", body, None, None).unwrap();
    let head = raw.split("\r\n\r\n").next().unwrap();
    assert!(head.contains("MIME-Version: 1.0"), "{head}");
    assert!(head.contains("multipart/alternative"), "{head}");
    assert_eq!(
        mime_parts(&raw, "text/plain"),
        ["Ask Jean <jean@example.com> if a < b && c > d\r\nThanks"]
    );
    let html = mime_parts(&raw, "text/html");
    assert_eq!(html.len(), 1);
    assert!(html[0].contains("&lt;jean@example.com&gt;"), "{}", html[0]);
    assert!(
        html[0].contains("a &lt; b &amp;&amp; c &gt; d<br>"),
        "{}",
        html[0]
    );
}

// GML-06: HTML bodies stay single-part HTML; attachments keep the alternative.
#[test]
fn html_body_and_attachments_keep_their_shape() {
    use super::compose::{
        compose_rfc2822, compose_rfc2822_with_attachments, ComposeRecipients, OutgoingAttachment,
    };
    let raw = compose_rfc2822("a@b.c", "S", "<div>Hi</div>", None, None).unwrap();
    assert!(raw.contains("MIME-Version: 1.0"));
    assert!(!raw.contains("multipart/alternative"));
    assert_eq!(mime_parts(&raw, "text/html"), ["<div>Hi</div>"]);

    let att = OutgoingAttachment {
        filename: "a.txt".into(),
        mime_type: "text/csv".into(),
        data: b"x".to_vec(),
    };
    let raw = compose_rfc2822_with_attachments(
        ComposeRecipients::to_only("a@b.c"),
        "S",
        "1 < 2",
        &[att],
        None,
        None,
    )
    .unwrap();
    assert!(raw.contains("multipart/mixed"));
    assert_eq!(mime_parts(&raw, "text/plain"), ["1 < 2"]);
    assert_eq!(mime_parts(&raw, "text/html"), ["1 &lt; 2"]);
}

// GML-06: the signature path escapes a plain body too.
#[test]
fn signature_append_escapes_plain_text() {
    let out = super::compose::append_gmail_signature("a < b\nc", "<b>Sig</b>");
    assert!(out.starts_with("a &lt; b<br>\nc"), "{out}");
}

async fn reply_to_raw(orig: serde_json::Value, subject_check: Option<&str>) -> String {
    let server = MockServer::start().await;
    mount_message(&server, "m1", orig).await;
    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/messages/send"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "sent1"})))
        .mount(&server)
        .await;
    let c = connector(&server, no_store());
    c.reply("m1", MessageContent::from_text("thanks"), true)
        .await
        .unwrap();
    let reqs = server.received_requests().await.unwrap();
    let post = reqs.iter().find(|r| r.method.as_str() == "POST").unwrap();
    let raw = decode_raw(&post.body);
    if let Some(subject) = subject_check {
        assert!(raw.contains(&format!("Subject: {subject}\r\n")), "{raw}");
    }
    raw
}

// GML-07: a reply goes to Reply-To when the original has one.
#[tokio::test]
async fn reply_uses_reply_to_header() {
    let orig = msg_json(
        "m1",
        &["INBOX"],
        "Notifications <noreply@shop.example>",
        serde_json::json!([{"name": "Reply-To", "value": "support@shop.example"}]),
    );
    let raw = reply_to_raw(orig, Some("Re: Quote")).await;
    assert_eq!(raw.lines().next().unwrap(), "To: support@shop.example");
}

// GML-07: without Reply-To the reply goes to From; "RE:" is not doubled.
#[tokio::test]
async fn reply_falls_back_to_from_and_keeps_existing_re_prefix() {
    let mut orig = msg_json(
        "m1",
        &["INBOX"],
        "Ann <ann@x.example>",
        serde_json::json!([]),
    );
    orig["payload"]["headers"][2]["value"] = serde_json::json!("RE: Quote");
    let raw = reply_to_raw(orig, Some("RE: Quote")).await;
    assert_eq!(raw.lines().next().unwrap(), "To: Ann <ann@x.example>");
}

// GML-07: replying to one's own sent message addresses its recipients.
#[tokio::test]
async fn reply_to_own_sent_message_goes_to_its_recipients() {
    let orig = msg_json(
        "m1",
        &["SENT"],
        "Me <me@example.com>",
        serde_json::json!([]),
    );
    let raw = reply_to_raw(orig, None).await;
    assert_eq!(raw.lines().next().unwrap(), "To: me@example.com");
}

/// What a guard checks before a reply is what the reply is sent to.
#[tokio::test]
async fn the_reply_target_names_every_address() {
    let server = MockServer::start().await;
    let targets = [
        (
            "forged",
            &["INBOX"],
            serde_json::json!([{"name": "Reply-To", "value": "\"Boss <boss@x.example>\" <evil@y.example>"}]),
        ),
        (
            "own",
            &["SENT"],
            serde_json::json!([{"name": "To", "value": "\"Doe, \\\"Jo\\\"\" <jo@x.example>, ann@x.example"}]),
        ),
    ];
    for (id, labels, headers) in targets {
        let mut msg = msg_json(id, labels, "Boss <boss@x.example>", headers.clone());
        // The first `To` of the fixture is the account itself.
        if id == "own" {
            msg["payload"]["headers"] = headers;
        }
        mount_message(&server, id, msg).await;
    }
    mount_message(
        &server,
        "nobody",
        serde_json::json!({"id": "nobody", "payload": {}}),
    )
    .await;
    let c = connector(&server, no_store());
    let addresses = |id: &'static str| {
        let c = &c;
        async move { c.reply_target(id).await.map(|t| t.addresses()) }
    };
    assert_eq!(addresses("forged").await.unwrap(), ["evil@y.example"]);
    assert_eq!(
        addresses("own").await.unwrap(),
        ["jo@x.example", "ann@x.example"]
    );
    assert!(addresses("nobody").await.is_err());
}

/// The address checked is the only one in the header, whatever the name.
#[test]
fn a_display_name_is_never_written_as_an_address() {
    use super::compose::{compose_rfc2822, mailbox_address, split_address_list};
    let header = |to: &str| {
        let raw = compose_rfc2822(to, "S", "b", None, None).unwrap();
        raw.lines().next().unwrap().to_string()
    };
    for (to, expected) in [
        ("<evil@y.com> <me@x.com>", "To: \"<evil@y.com>\" <me@x.com>"),
        (
            "\"\" evil@y.com; <me@x.com>",
            "To: \"\\\"\\\" evil@y.com;\" <me@x.com>",
        ),
        (
            "\"a <evil@y.com>\" <me@x.com>",
            "To: \"a <evil@y.com>\" <me@x.com>",
        ),
        (
            "\"Bob \\\"X, Y\\\" Z\" <me@x.com>",
            "To: \"Bob \\\"X, Y\\\" Z\" <me@x.com>",
        ),
    ] {
        assert_eq!(header(to), expected, "{to}");
        assert_eq!(split_address_list(to).len(), 1, "{to}");
        assert_eq!(mailbox_address(to), "me@x.com", "{to}");
    }
    let accented = header("\"É <victim@z.com>\" <x@y.com>");
    assert!(accented.ends_with("?= <x@y.com>"), "{accented}");
    assert!(!accented.contains("victim"), "{accented}");
    // Not an address followed by a name: left whole, so no list allows it.
    assert_eq!(
        mailbox_address("<me@x.com> evil@y.com"),
        "<me@x.com> evil@y.com"
    );
}

// GML-07: reply-all puts Reply-To in the sender's slot.
#[test]
fn reply_all_uses_reply_to_for_the_sender() {
    let msg: crate::api::GmailMessage = serde_json::from_value(serde_json::json!({
        "id": "m1", "payload": {"headers": [
            {"name": "From", "value": "noreply@shop.example"},
            {"name": "Reply-To", "value": "support@shop.example"},
            {"name": "To", "value": "me@example.com, bob@example.com"}]}}))
    .unwrap();
    let r = super::api_methods::build_reply_all_recipients(&msg, "me@example.com");
    assert_eq!(r, "support@shop.example, bob@example.com");
}

// GML-11: more than 10 history pages are all read.
#[tokio::test]
async fn history_reads_past_ten_pages() {
    use wiremock::matchers::{query_param, query_param_is_missing};
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/history"))
        .and(query_param_is_missing("pageToken"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "history": [], "nextPageToken": "p1", "historyId": "999"})))
        .mount(&server)
        .await;
    for page in 1..=10 {
        let next = if page < 10 {
            serde_json::json!(format!("p{}", page + 1))
        } else {
            serde_json::Value::Null
        };
        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/history"))
            .and(query_param("pageToken", format!("p{page}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "history": [], "nextPageToken": next, "historyId": "999"})))
            .mount(&server)
            .await;
    }
    let api = GmailApiClient::with_base_url("t", &server.uri());
    let resp = api.list_history("100", Some("INBOX")).await.unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 11);
    assert_eq!(resp.history_id.as_deref(), Some("999"));
}

// GML-11: endless paging does not advance the cursor past unread pages.
#[tokio::test]
async fn endless_history_falls_back_instead_of_advancing() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/history"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "history": [], "nextPageToken": "more", "historyId": "999"})))
        .mount(&server)
        .await;
    let api = GmailApiClient::with_base_url("t", &server.uri());
    let err = api.list_history("100", Some("INBOX")).await.unwrap_err();
    assert!(matches!(err, crate::error::GmailError::HistoryTruncated));
}

async fn history_with_m1(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/history"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "history": [{"messagesAdded": [{"message": {"id": "m1", "threadId": "t1"}}]}],
            "historyId": "200"})))
        .mount(server)
        .await;
}

// GML-12: a transient fetch failure keeps the cursor so the message is retried.
#[tokio::test]
async fn transient_fetch_failure_keeps_the_cursor() {
    let server = MockServer::start().await;
    let db = Database::open_in_memory().unwrap();
    db.set_sync_state("gmail", "history_id", "100").unwrap();
    history_with_m1(&server).await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/m1"))
        .respond_with(ResponseTemplate::new(503).set_body_string("x"))
        .mount(&server)
        .await;
    let c = connector(&server, no_store());
    assert!(c.incremental_sync(&db).await.is_err());
    assert_eq!(
        db.get_sync_state("gmail", "history_id").unwrap().as_deref(),
        Some("100")
    );
}

// GML-12: a deleted message (404) is skipped and the cursor advances.
#[tokio::test]
async fn deleted_message_is_skipped_and_cursor_advances() {
    let server = MockServer::start().await;
    let db = Database::open_in_memory().unwrap();
    db.set_sync_state("gmail", "history_id", "100").unwrap();
    history_with_m1(&server).await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/m1"))
        .respond_with(google_error(
            404,
            "notFound",
            "Requested entity was not found.",
        ))
        .mount(&server)
        .await;
    let c = connector(&server, no_store());
    c.incremental_sync(&db).await.unwrap();
    assert_eq!(
        db.get_sync_state("gmail", "history_id").unwrap().as_deref(),
        Some("200")
    );
}

// GML-13: a body Gmail moved out of line is downloaded and stored in full.
#[tokio::test]
async fn large_body_is_fetched_and_stored_in_full() {
    let server = MockServer::start().await;
    let db = Database::open_in_memory().unwrap();
    let full = "Full report line. ".repeat(50);
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/m1/attachments/ATT1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": URL_SAFE_NO_PAD.encode(&full), "size": full.len()})))
        .expect(1)
        .mount(&server)
        .await;
    let msg: crate::api::GmailMessage = serde_json::from_value(serde_json::json!({
        "id": "m1", "threadId": "t1", "snippet": "First 100 chars only...",
        "internalDate": "1741700000000", "labelIds": ["INBOX"],
        "payload": {"mimeType": "multipart/alternative",
            "headers": [{"name": "From", "value": "a@b.c"}, {"name": "Subject", "value": "Big"}],
            "parts": [
              {"mimeType": "text/plain", "filename": "", "body": {"attachmentId": "ATT1", "size": 900}},
              {"mimeType": "text/html", "filename": "", "body": {"attachmentId": "ATT2", "size": 1900}}]}}))
    .unwrap();
    let c = connector(&server, no_store());
    let api = GmailApiClient::with_base_url("t", &server.uri());
    c.store_fetched(&db, &api, &msg).await.unwrap();
    let stored = db.get_message("gmail-m1").unwrap().unwrap();
    assert_eq!(stored.body.as_deref(), Some(full.as_str()));
}

// GML-15: quoted display names with commas survive reply-all.
#[test]
fn reply_all_keeps_quoted_commas() {
    let msg: crate::api::GmailMessage = serde_json::from_value(serde_json::json!({
        "id": "m1", "payload": {"headers": [
            {"name": "From", "value": "\"Doe, John\" <john@corp.example>"},
            {"name": "To", "value": "me@example.com, \"Doe, Jane\" <jane@corp.example>"}]}}))
    .unwrap();
    let r = super::api_methods::build_reply_all_recipients(&msg, "me@example.com");
    assert_eq!(
        r,
        "\"Doe, John\" <john@corp.example>, \"Doe, Jane\" <jane@corp.example>"
    );
}

// GML-15: a reply-all draft leaves out the account owner even when the
// connection is not named after the address.
#[tokio::test]
async fn reply_all_draft_excludes_the_account_owner() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "emailAddress": "me@example.com", "historyId": "1"})))
        .mount(&server)
        .await;
    mount_message(
        &server,
        "m1",
        msg_json(
            "m1",
            &["INBOX"],
            "Ann <ann@x.example>",
            serde_json::json!([]),
        ),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/drafts"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "d1"})))
        .mount(&server)
        .await;
    let c = connector(&server, no_store());
    c.create_draft(
        super::compose::DraftRecipients::default(),
        "Re: Quote",
        "ok",
        Some("m1"),
        &[],
        super::compose::ComposeSignature::None,
    )
    .await
    .unwrap();
    let reqs = server.received_requests().await.unwrap();
    let post = reqs.iter().find(|r| r.method.as_str() == "POST").unwrap();
    let body: serde_json::Value = serde_json::from_slice(&post.body).unwrap();
    let raw = String::from_utf8(
        URL_SAFE_NO_PAD
            .decode(body["message"]["raw"].as_str().unwrap())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(raw.lines().next().unwrap(), "To: Ann <ann@x.example>");
}

/// Decode a header value made of RFC 2047 B-encoded words (folded or not).
fn decode_encoded_words(value: &str) -> String {
    use base64::engine::general_purpose::STANDARD;
    let mut bytes = Vec::new();
    for word in value.split_whitespace() {
        let inner = word
            .strip_prefix("=?UTF-8?B?")
            .and_then(|w| w.strip_suffix("?="))
            .expect("an encoded-word");
        bytes.extend(STANDARD.decode(inner).unwrap());
    }
    String::from_utf8(bytes).unwrap()
}

// GML-20 (a): long non-ASCII subjects are split into short folded words.
#[test]
fn long_non_ascii_subject_is_folded_into_valid_encoded_words() {
    use super::compose::compose_rfc2822;
    let subject = "Réunion de planification trimestrielle – équipe produit et ingénierie";
    let raw = compose_rfc2822("a@b.c", subject, "body", None, None).unwrap();
    let head = raw.split("\r\n\r\n").next().unwrap();
    for line in head.split("\r\n") {
        assert!(line.len() <= 76, "line too long ({}): {line}", line.len());
    }
    // Unfold, then decode the Subject value.
    let unfolded = head.replace("\r\n ", " ");
    let value = unfolded
        .lines()
        .find_map(|l| l.strip_prefix("Subject: "))
        .unwrap();
    assert!(value.split_whitespace().count() > 1);
    assert_eq!(decode_encoded_words(value), subject);
}

// GML-20 (b, c, d): RFC 2231 file names, quoted specials, bare EAI address.
#[test]
fn names_and_addresses_are_written_in_valid_header_syntax() {
    use super::compose::{
        compose_rfc2822, compose_rfc2822_with_attachments, ComposeRecipients, OutgoingAttachment,
    };
    let att = OutgoingAttachment {
        filename: "café.pdf".into(),
        mime_type: "application/pdf".into(),
        data: b"x".to_vec(),
    };
    let raw = compose_rfc2822_with_attachments(
        ComposeRecipients::to_only("a@b.c"),
        "S",
        "b",
        &[att],
        None,
        None,
    )
    .unwrap();
    assert!(raw.contains("filename*=UTF-8''caf%C3%A9.pdf"), "{raw}");
    assert!(!raw.contains("café"));

    let raw = compose_rfc2822("J. Doe <j@x.example>", "S", "b", None, None).unwrap();
    assert_eq!(raw.lines().next().unwrap(), "To: \"J. Doe\" <j@x.example>");

    let raw = compose_rfc2822("renée@exemple.fr", "S", "b", None, None).unwrap();
    assert_eq!(raw.lines().next().unwrap(), "To: renée@exemple.fr");
}

// CAL-13 (Gmail half): ids are percent-encoded as one path segment.
#[tokio::test]
async fn ids_cannot_change_the_endpoint() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let api = GmailApiClient::with_base_url("t", &server.uri());
    let _ = api.get_thread("abc/../../labels").await;
    let _ = api.get_message("m1?format=raw").await;
    let paths: Vec<String> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| r.url.path().to_string())
        .collect();
    assert!(
        paths.contains(&"/gmail/v1/users/me/threads/abc%2F..%2F..%2Flabels".to_string()),
        "{paths:?}"
    );
    assert!(
        paths.contains(&"/gmail/v1/users/me/messages/m1%3Fformat%3Draw".to_string()),
        "{paths:?}"
    );
}

// GML-22: In-Reply-To is not turned into a row id that can never match.
#[test]
fn in_reply_to_does_not_become_a_bogus_reply_to_id() {
    let server_uri = "http://127.0.0.1:9";
    let c = GmailConnector::new("gmail", None, no_store(), 30).with_api_base_url(server_uri);
    let db = Database::open_in_memory().unwrap();
    let msg: crate::api::GmailMessage = serde_json::from_value(msg_json(
        "m2",
        &["INBOX"],
        "Ann <ann@x.example>",
        serde_json::json!([{"name": "In-Reply-To", "value": "<m1@mail>"}]),
    ))
    .unwrap();
    c.store_message(&db, &msg).unwrap();
    let stored = db.get_message("gmail-m2").unwrap().unwrap();
    assert_eq!(stored.reply_to_id, None);
}

// GML-22: a message without an id is skipped, not stored as "{connection}-".
#[test]
fn message_without_id_is_skipped() {
    let c = GmailConnector::new("gmail", None, no_store(), 30);
    let db = Database::open_in_memory().unwrap();
    let mut json = msg_json(
        "x",
        &["INBOX"],
        "Ann <ann@x.example>",
        serde_json::json!([]),
    );
    json.as_object_mut().unwrap().remove("id");
    let msg: crate::api::GmailMessage = serde_json::from_value(json).unwrap();
    c.store_message(&db, &msg).unwrap();
    assert!(db.get_message("gmail-").unwrap().is_none());
}

// GML-22: forward re-attaches the original message's attachments.
#[tokio::test]
async fn forward_carries_the_original_attachments() {
    let server = MockServer::start().await;
    let orig = serde_json::json!({
        "id": "m1", "threadId": "t1", "labelIds": ["INBOX"],
        "payload": {"mimeType": "multipart/mixed",
            "headers": [{"name": "From", "value": "a@b.c"}, {"name": "Subject", "value": "Invoice"}],
            "parts": [
                {"mimeType": "text/plain", "body": {"data": URL_SAFE_NO_PAD.encode("see attached")}},
                {"mimeType": "application/pdf", "filename": "invoice.pdf",
                 "body": {"attachmentId": "A1", "size": 3}}]}});
    mount_message(&server, "m1", orig).await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/m1/attachments/A1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": URL_SAFE_NO_PAD.encode("PDF"), "size": 3})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/messages/send"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "f1"})))
        .mount(&server)
        .await;
    let c = connector(&server, no_store());
    let id = c
        .forward(
            "m1",
            "t1",
            "bob@example.com",
            void_core::connector::ForwardOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(id, "f1");
    let reqs = server.received_requests().await.unwrap();
    let post = reqs.iter().find(|r| r.method.as_str() == "POST").unwrap();
    let raw = decode_raw(&post.body);
    assert!(raw.contains("multipart/mixed"), "{raw}");
    assert!(raw.contains("filename=\"invoice.pdf\""), "{raw}");
    assert!(raw.contains("Subject: Fwd: Invoice\r\n"));
}

// GML-22: a stored row of another Gmail account is not served for this one.
#[test]
fn stored_rows_of_another_account_are_not_served() {
    let db = Database::open_in_memory().unwrap();
    let other = GmailConnector::new("other", None, no_store(), 30);
    let msg: crate::api::GmailMessage = serde_json::from_value(msg_json(
        "m1",
        &["INBOX"],
        "Ann <ann@x.example>",
        serde_json::json!([]),
    ))
    .unwrap();
    other.store_message(&db, &msg).unwrap();
    let mine = ["me@example.com".to_string(), "gmail".to_string()];
    assert!(super::store::load_stored_message(&db, "m1", &mine).is_none());
    assert!(super::store::load_stored_thread(&db, "t1", &mine).is_none());
    let theirs = ["other".to_string()];
    assert!(super::store::load_stored_message(&db, "m1", &theirs).is_some());
}

// GML-19: archive_batch removes INBOX through batchModify; unarchive labels the thread.
#[tokio::test]
async fn archive_and_unarchive_reach_gmail() {
    use wiremock::matchers::body_partial_json;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/threads/t1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "t1", "messages": [{"id": "m1", "internalDate": "1", "labelIds": ["INBOX"]}]})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/messages/batchModify"))
        .and(body_partial_json(
            serde_json::json!({"ids": ["m1"], "removeLabelIds": ["INBOX"]}),
        ))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/threads/t1/modify"))
        .and(body_partial_json(
            serde_json::json!({"addLabelIds": ["INBOX"]}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "t1"})))
        .expect(1)
        .mount(&server)
        .await;
    let c = connector(&server, no_store());
    c.archive_batch(&["m1"], "t1").await.unwrap();
    c.unarchive("m1", "t1").await.unwrap();
}

// GML-19: the sync loop runs the first sync and stops on cancellation.
#[tokio::test]
async fn start_sync_stops_when_cancelled() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "emailAddress": "me@example.com", "historyId": "5"})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/history"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"historyId": "5"})),
        )
        .mount(&server)
        .await;
    let db = std::sync::Arc::new(Database::open_in_memory().unwrap());
    let cancel = tokio_util::sync::CancellationToken::new();
    let c = connector(&server, no_store());
    let stopper = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        stopper.cancel();
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        c.start_sync(db.clone(), cancel),
    )
    .await
    .expect("loop must stop on cancel")
    .unwrap();
    assert_eq!(
        db.get_sync_state("gmail", "history_id").unwrap().as_deref(),
        Some("5")
    );
}

// GML-19: a 401 in the middle of an INBOX refresh renews the token and retries.
#[tokio::test]
async fn refresh_renews_the_token_after_a_401() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "messages": [{"id": "m1", "threadId": "t1"}]})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/m1"))
        .respond_with(google_error(401, "authError", "Invalid Credentials"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    mount_message(
        &server,
        "m1",
        msg_json(
            "m1",
            &["INBOX"],
            "Ann <ann@x.example>",
            serde_json::json!([]),
        ),
    )
    .await;
    let db = Database::open_in_memory().unwrap();
    let c = connector(&server, no_store());
    c.refresh_inbox(&db).await.unwrap();
    assert!(db.get_message("gmail-m1").unwrap().is_some());
}

// GML-08: a failed first sync (offline start) is retried by the loop instead
// of failing the connector.
#[tokio::test]
async fn initial_sync_failure_is_retried_inside_the_loop() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(google_error(401, "authError", "Invalid Credentials"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "emailAddress": "me@example.com", "historyId": "7"})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/history"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"historyId": "7"})),
        )
        .mount(&server)
        .await;
    let db = std::sync::Arc::new(Database::open_in_memory().unwrap());
    let cancel = tokio_util::sync::CancellationToken::new();
    let c = GmailConnector::new("gmail", None, no_store(), 1).with_api_base_url(&server.uri());
    let watcher_db = db.clone();
    let stopper = cancel.clone();
    tokio::spawn(async move {
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if watcher_db
                .get_sync_state("gmail", "history_id")
                .unwrap()
                .is_some()
            {
                break;
            }
        }
        stopper.cancel();
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        c.start_sync(db.clone(), cancel),
    )
    .await
    .expect("loop stops on cancel")
    .expect("start_sync must not fail on a failed first sync");
    assert_eq!(
        db.get_sync_state("gmail", "history_id").unwrap().as_deref(),
        Some("7")
    );
}

// CORE-04 follow-up: mail the account sent carries the own-message flag the
// hook guard skips.
#[test]
fn own_sent_mail_is_flagged_for_the_hook_guard() {
    let c = GmailConnector::new("gmail", None, no_store(), 30);
    let db = Database::open_in_memory().unwrap();
    for (id, labels) in [("own", &["SENT", "INBOX"][..]), ("theirs", &["INBOX"][..])] {
        let msg: crate::api::GmailMessage = serde_json::from_value(msg_json(
            id,
            labels,
            "Me <me@example.com>",
            serde_json::json!([]),
        ))
        .unwrap();
        c.store_message(&db, &msg).unwrap();
    }
    let flag = |id: &str| {
        db.get_message(&format!("gmail-{id}"))
            .unwrap()
            .unwrap()
            .metadata
            .and_then(|m| m.get("is_from_me").cloned())
    };
    assert_eq!(flag("own"), Some(serde_json::json!(true)));
    assert_eq!(flag("theirs"), None);
    let from_me = |id: &str| {
        let m = db.get_message(&format!("gmail-{id}")).unwrap().unwrap();
        m.is_from_me
    };
    assert_eq!(from_me("own"), Some(true));
    assert_eq!(from_me("theirs"), Some(false));
}

/// GH-226: mail stored before `is_from_me` was. Gmail says which of it the
/// account sent, aliases included; it is asked once.
#[tokio::test]
async fn old_mail_is_attributed_with_the_sent_label() {
    let server = MockServer::start().await;
    let listing = |labels: &'static str, ids: &[&str]| {
        let ids: Vec<_> = ids
            .iter()
            .map(|id| serde_json::json!({"id": id, "threadId": "t1"}))
            .collect();
        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/messages"))
            .and(wiremock::matchers::query_param("labelIds", labels))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "messages": ids })),
            )
    };
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "emailAddress": "me@example.com", "historyId": "7"})))
        .mount(&server)
        .await;
    listing("INBOX", &[]).mount(&server).await;
    // The first answer fails: nothing is guessed, the next start asks again.
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .and(wiremock::matchers::query_param("labelIds", "SENT"))
        .respond_with(google_error(400, "invalidArgument", "no"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    listing("SENT", &["mine", "alias"])
        .expect(1)
        .mount(&server)
        .await;

    let db = Database::open_in_memory().unwrap();
    let conv = void_core::test_fixtures::make_conversation("c", "me@example.com", "t1");
    db.upsert_conversation(&conv).unwrap();
    for (id, sender) in [
        ("mine", "me@example.com"),
        ("alias", "sales@example.com"),
        ("bob", "bob@x.example"),
    ] {
        let mut m = void_core::test_fixtures::make_message(id, "c", "me@example.com", "hi", 1_000);
        (m.sender, m.external_id) = (sender.into(), id.into());
        db.upsert_message(&m).unwrap();
    }
    let flags =
        || ["mine", "alias", "bob"].map(|id| db.get_message(id).unwrap().unwrap().is_from_me);

    connector(&server, no_store())
        .initial_sync(&db)
        .await
        .unwrap();
    assert_eq!(flags(), [None, None, None]);
    for _ in 0..2 {
        connector(&server, no_store())
            .initial_sync(&db)
            .await
            .unwrap();
        assert_eq!(flags(), [Some(true), Some(true), Some(false)]);
    }
    let me = db.identity("me@example.com").unwrap().unwrap();
    assert_eq!(me.ids, ["me@example.com", "sales@example.com"]);
}

// GML-22 item 3: Gmail's read state is mirrored into the store.
#[tokio::test]
async fn remote_read_state_is_mirrored_locally() {
    let server = MockServer::start().await;
    let db = Database::open_in_memory().unwrap();
    let c = connector(&server, no_store());
    let msg: crate::api::GmailMessage = serde_json::from_value(msg_json(
        "m1",
        &["INBOX", "UNREAD"],
        "Ann <ann@x.example>",
        serde_json::json!([]),
    ))
    .unwrap();
    c.store_message(&db, &msg).unwrap();
    let unread = |db: &Database| {
        db.get_conversation("gmail-t1")
            .unwrap()
            .unwrap()
            .unread_count
    };
    assert_eq!(unread(&db), Some(1));

    // Read on the phone: history reports UNREAD removed.
    db.set_sync_state("gmail", "history_id", "100").unwrap();
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/history"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "history": [{"labelsRemoved": [
                {"message": {"id": "m1", "threadId": "t1"}, "labelIds": ["UNREAD"]}]}],
            "historyId": "101"})))
        .mount(&server)
        .await;
    c.incremental_sync(&db).await.unwrap();
    assert_eq!(unread(&db), Some(0));
    let stored = db.get_message("gmail-m1").unwrap().unwrap();
    assert_eq!(stored.is_read, Some(true));
    let flag = db
        .get_message("gmail-m1")
        .unwrap()
        .unwrap()
        .metadata
        .unwrap()["unread"]
        .clone();
    assert_eq!(flag, serde_json::json!(false));
}

// GML-18: one account identity: a profile without an address stops the
// first sync instead of storing rows under the connection name.
#[tokio::test]
async fn initial_sync_needs_the_account_address() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"historyId": "1"})),
        )
        .mount(&server)
        .await;
    let db = Database::open_in_memory().unwrap();
    let err = connector(&server, no_store())
        .initial_sync(&db)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no email address"), "{err}");
    assert_eq!(db.get_sync_state("gmail", "history_id").unwrap(), None);
}

/// Gmail with `m1` both listed in INBOX and in the history since the cursor.
async fn m1_arrived(server: &MockServer) {
    history_with_m1(server).await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "emailAddress": "gmail", "historyId": "200"})))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "messages": [{"id": "m1", "threadId": "t1"}]})))
        .mount(server)
        .await;
    let m1 = msg_json(
        "m1",
        &["INBOX"],
        "Ann <ann@x.example>",
        serde_json::json!([]),
    );
    mount_message(server, "m1", m1).await;
}

// GP-2: mail that arrived while the daemon was down, or since the last poll
// when a full refresh is due, fires its hook. The refresh used to store it
// first, without hooks. A first sync still fires none.
#[tokio::test]
async fn new_mail_fires_its_hook_when_a_refresh_is_due() {
    let server = MockServer::start().await;
    m1_arrived(&server).await;
    for (cursor, expected) in [(Some("100"), vec!["gmail-m1"]), (None, vec![])] {
        let db = std::sync::Arc::new(Database::open_in_memory().unwrap());
        if let Some(cursor) = cursor {
            db.set_sync_state("gmail", "history_id", cursor).unwrap();
        }
        let (runner, runs) = void_core::test_fixtures::hooks::counting_hook_runner();
        db.set_hook_runner(runner);
        let c = connector(&server, no_store());
        let mut refresh = super::sync::Refresh::done();
        refresh.due = c.initial_sync(&db).await.unwrap();
        assert_eq!(refresh.due, cursor.is_some());
        c.sync_then_refresh(&db, &mut refresh).await;
        assert!(!refresh.due);
        assert!(db.get_message("gmail-m1").unwrap().is_some());
        assert_eq!(runs.settled_runs().await, expected);
    }
}

// GP-2: a refresh waits for a history that cannot be read, then runs anyway.
#[tokio::test]
async fn a_due_refresh_waits_for_the_history_but_not_for_ever() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/history"))
        .respond_with(google_error(400, "invalid", "no"))
        .mount(&server)
        .await;
    m1_arrived(&server).await;
    let db = Database::open_in_memory().unwrap();
    db.set_sync_state("gmail", "history_id", "100").unwrap();
    let c = connector(&server, no_store());
    let mut refresh = super::sync::Refresh::done();
    refresh.due = true;
    for _ in 0..4 {
        c.sync_then_refresh(&db, &mut refresh).await;
        assert!(refresh.due && db.get_message("gmail-m1").unwrap().is_none());
    }
    c.sync_then_refresh(&db, &mut refresh).await;
    assert!(!refresh.due && db.get_message("gmail-m1").unwrap().is_some());
}

// GP-8: a body that cannot be downloaded now is retried instead of leaving
// the snippet for good; one that never will be does not hold the cursor.
#[tokio::test]
async fn a_failed_body_download_is_retried_only_when_it_may_work() {
    let snippet_only = |answer| async move {
        let server = MockServer::start().await;
        history_with_m1(&server).await;
        let m1 = serde_json::json!({
            "id": "m1", "threadId": "t1", "snippet": "First 100 chars only...",
            "internalDate": "1741700000000", "labelIds": ["INBOX"],
            "payload": {"mimeType": "text/html",
                "headers": [{"name": "From", "value": "a@b.c"}],
                "body": {"attachmentId": "ATT1", "size": 90000}}});
        mount_message(&server, "m1", m1).await;
        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/messages/m1/attachments/ATT1"))
            .respond_with(answer)
            .mount(&server)
            .await;
        let db = Database::open_in_memory().unwrap();
        db.set_sync_state("gmail", "history_id", "100").unwrap();
        let synced = connector(&server, no_store()).incremental_sync(&db).await;
        let cursor = db.get_sync_state("gmail", "history_id").unwrap().unwrap();
        (synced.is_ok(), cursor, db.get_message("gmail-m1").unwrap())
    };

    let (ok, cursor, stored) = snippet_only(ResponseTemplate::new(503)).await;
    assert!(!ok && stored.is_none());
    assert_eq!(cursor, "100");

    for answer in [
        google_error(404, "notFound", "gone"),
        ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": "%%%", "size": 3})),
    ] {
        let (ok, cursor, stored) = snippet_only(answer).await;
        assert!(ok);
        assert_eq!(cursor, "200");
        let stored = stored.unwrap();
        assert_eq!(stored.body.as_deref(), Some("First 100 chars only..."));
        // Not served as the full body by `gmail thread`.
        assert!(!super::store::stored_body_is_complete(&stored));
    }
}

// GP-11: a thread whose labels could not be checked is checked again.
#[tokio::test]
async fn a_failed_thread_check_keeps_the_cursor_only_when_it_may_work() {
    // R2-GS-5: 403 is also how Gmail says that the quota is spent.
    for (status, reason, cursor) in [
        (503, "backendError", "100"),
        (403, "forbidden", "200"),
        (403, "rateLimitExceeded", "100"),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/history"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "history": [{"labelsRemoved": [
                    {"message": {"id": "m1", "threadId": "t1"}, "labelIds": ["INBOX"]}]}],
                "historyId": "200"})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/threads/t1"))
            .respond_with(google_error(status, reason, "no"))
            .mount(&server)
            .await;
        let db = Database::open_in_memory().unwrap();
        db.set_sync_state("gmail", "history_id", "100").unwrap();
        let _ = connector(&server, no_store()).incremental_sync(&db).await;
        let stored = db.get_sync_state("gmail", "history_id").unwrap();
        assert_eq!(stored.as_deref(), Some(cursor), "{status} {reason}");
    }
}

/// The error of reading a JSON answer from a server that sends `answer` and
/// closes the connection.
async fn answer_error(answer: &'static str) -> crate::error::GmailError {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let _ = stream.read(&mut [0; 4096]).await;
        stream.write_all(answer.as_bytes()).await.unwrap();
    });
    GmailApiClient::with_base_url("t", &url)
        .get_message("m1")
        .await
        .unwrap_err()
}

// GP-11: a connection lost half-way through an answer is worth a retry, an
// answer that is not JSON is not.
#[tokio::test]
async fn a_cut_answer_is_transient_and_a_malformed_one_is_not() {
    let cut = answer_error("HTTP/1.1 200 OK\r\ncontent-length: 500\r\n\r\n{\"id\": ").await;
    assert!(super::sync::is_transient(&cut), "{cut:?}");
    let malformed = answer_error("HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\n<html").await;
    assert!(!super::sync::is_transient(&malformed), "{malformed:?}");
}

// R3-CO-8: a token that Google refuses before its expiry (revoked, or the clock
// of the machine is late) is renewed. It was read again from memory, then from
// the token file, for up to an hour.
#[tokio::test]
async fn a_token_refused_before_its_expiry_is_renewed() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(google_error(401, "authError", "Invalid Credentials"))
        .mount(&server)
        .await;
    Mock::given(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "ya29.new", "expires_in": 3600})))
        .expect(1)
        .mount(&server)
        .await;
    let store = tempfile::tempdir().unwrap();
    let creds = store.path().join("creds.json");
    let app = serde_json::json!({"installed": {
        "client_id": "c", "client_secret": "s", "auth_uri": "https://a.example",
        "token_uri": format!("{}/token", server.uri())}});
    std::fs::write(&creds, app.to_string()).unwrap();
    let c = connector(&server, store.path());
    crate::auth::TokenCache {
        access_token: "ya29.old".into(),
        refresh_token: Some("1//r".into()),
        expires_at: Some(chrono::Utc::now().timestamp() + 3600),
    }
    .save(&c.token_path())
    .unwrap();
    let token = || async {
        let file = c.token_path();
        let token = c.token.get(&c.http, &file, "gmail", creds.to_str());
        token.await.unwrap()
    };
    assert_eq!(token().await, "ya29.old");

    let db = Database::open_in_memory().unwrap();
    db.set_sync_state("gmail", "history_id", "100").unwrap();
    c.sync_then_refresh(&db, &mut super::sync::Refresh::done())
        .await;
    assert_eq!(token().await, "ya29.new");
    assert_eq!(token().await, "ya29.new");
}

/// Reading a thread leaves the messages after the one named, and marking it
/// unread leaves those before it and the user's own.
#[tokio::test]
async fn a_thread_is_read_up_to_a_message_and_unread_from_it() {
    let request = void_core::read_state::ReadRequest {
        conversation_external_id: "t1".into(),
        external_id: "b".into(),
        timestamp: 2,
        messages: vec![],
    };
    for (unread, labels, expected) in [
        (
            false,
            serde_json::json!(["INBOX", "UNREAD"]),
            serde_json::json!({"ids": ["a", "b"], "addLabelIds": [], "removeLabelIds": ["UNREAD"]}),
        ),
        (
            true,
            serde_json::json!(["INBOX"]),
            serde_json::json!({"ids": ["b", "c"], "addLabelIds": ["UNREAD"], "removeLabelIds": []}),
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/gmail/v1/users/me/threads/t1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "t1",
            "messages": [
                {"id": "a", "internalDate": "1000", "labelIds": labels},
                {"id": "b", "internalDate": "2000", "labelIds": labels},
                {"id": "c", "internalDate": "3000", "labelIds": labels},
                {"id": "mine", "internalDate": "4000", "labelIds": ["SENT"]}
            ]})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/gmail/v1/users/me/messages/batchModify"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let c = connector(&server, no_store());
        if unread {
            c.mark_unread(&request).await.unwrap();
        } else {
            c.mark_read(&request).await.unwrap();
        }
        let requests = server.received_requests().await.unwrap();
        let body: serde_json::Value = requests.last().unwrap().body_json().unwrap();
        let lists = |key: &str| body.get(key).cloned().unwrap_or(serde_json::json!([]));
        for key in ["ids", "addLabelIds", "removeLabelIds"] {
            assert_eq!(lists(key), expected[key], "{key}");
        }
    }
}
