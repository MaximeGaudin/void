use super::api_methods::{
    build_reply_all_recipients, create_draft_with_api, list_draft_refs_with_api,
    list_drafts_with_api, search_with_api,
};
use super::*;
use crate::api::{GmailApiClient, GmailMessage};
use base64::Engine;
use void_core::db::Database;
use void_core::models::{Conversation, ConversationKind, Message};
use wiremock::matchers::{method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn make_message(from: &str, to: &str, cc: Option<&str>) -> GmailMessage {
    let mut headers = vec![
        serde_json::json!({"name": "From", "value": from}),
        serde_json::json!({"name": "To",   "value": to}),
    ];
    if let Some(c) = cc {
        headers.push(serde_json::json!({"name": "Cc", "value": c}));
    }
    serde_json::from_value(serde_json::json!({
        "id": "m1",
        "threadId": "t1",
        "payload": { "headers": headers }
    }))
    .unwrap()
}

#[tokio::test]
async fn api_list_messages_paginates() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .and(query_param_is_missing("pageToken"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "messages": [
                {"id": "m1", "threadId": "t1"},
                {"id": "m2", "threadId": "t1"}
            ],
            "nextPageToken": "page2"
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .and(query_param("pageToken", "page2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "messages": [
                {"id": "m3", "threadId": "t2"}
            ]
        })))
        .mount(&server)
        .await;

    let api = GmailApiClient::with_base_url("test-token", &server.uri());

    let mut all_messages = Vec::new();
    let mut page_token: Option<String> = None;

    loop {
        let resp = api
            .list_messages(100, page_token.as_deref(), Some(&["INBOX"]), None)
            .await
            .unwrap();
        if let Some(msgs) = resp.messages {
            all_messages.extend(msgs);
        }
        page_token = resp.next_page_token;
        if page_token.is_none() {
            break;
        }
    }

    assert_eq!(all_messages.len(), 3);
    assert_eq!(all_messages[0].id, "m1");
    assert_eq!(all_messages[1].id, "m2");
    assert_eq!(all_messages[2].id, "m3");
}

#[tokio::test]
async fn initial_sync_saves_history_id() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "emailAddress": "test@example.com",
            "historyId": "12345"
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "messages": [{"id": "m1", "threadId": "t1"}]
        })))
        .mount(&server)
        .await;

    let full_message = serde_json::json!({
        "id": "m1",
        "threadId": "t1",
        "snippet": "Hello",
        "internalDate": "1741700000000",
        "labelIds": ["INBOX"],
        "payload": {
            "mimeType": "text/plain",
            "headers": [
                {"name": "From", "value": "sender@example.com"},
                {"name": "Subject", "value": "Test Subject"},
                {"name": "Date", "value": "Wed, 11 Mar 2026 10:00:00 +0000"}
            ],
            "body": {"data": "SGVsbG8gV29ybGQ", "size": 11}
        }
    });

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/m1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(full_message))
        .mount(&server)
        .await;

    let api = GmailApiClient::with_base_url("test-token", &server.uri());
    let db = Database::open_in_memory().unwrap();

    let config_id = "test-gmail";
    let profile = api.get_profile().await.unwrap();

    if let Some(history_id) = &profile.history_id {
        db.set_sync_state(config_id, "history_id", history_id)
            .unwrap();
    }

    let mut page_token: Option<String> = None;
    loop {
        let resp = api
            .list_messages(100, page_token.as_deref(), Some(&["INBOX"]), None)
            .await
            .unwrap();
        if let Some(msgs) = resp.messages {
            for msg_ref in &msgs {
                let msg = api.get_message(&msg_ref.id).await.unwrap();
                let msg_id = msg.id.as_deref().unwrap_or("");
                let thread_id = msg.thread_id.as_deref().unwrap_or(msg_id);
                let from = msg.get_header("From").unwrap_or_default();
                let connection_id = profile
                    .email_address
                    .as_deref()
                    .unwrap_or(config_id)
                    .to_string();
                let conv_id = format!("{}-{}", connection_id, thread_id);
                let subject = msg
                    .get_header("Subject")
                    .unwrap_or_else(|| "(no subject)".into());

                let conversation = Conversation {
                    id: conv_id.clone(),
                    connection_id: connection_id.clone(),
                    connector: "gmail".into(),
                    external_id: thread_id.to_string(),
                    name: Some(subject),
                    kind: ConversationKind::Thread,
                    last_message_at: msg
                        .internal_date
                        .as_deref()
                        .and_then(|d| d.parse().ok())
                        .map(|ms: i64| ms / 1000),
                    unread_count: 0,
                    is_muted: false,
                    metadata: None,
                };
                db.upsert_conversation(&conversation).unwrap();

                let message = Message {
                    id: format!("{}-{}", connection_id, msg_id),
                    conversation_id: conv_id,
                    connection_id: connection_id.clone(),
                    connector: "gmail".into(),
                    external_id: msg_id.to_string(),
                    sender: from
                        .find('<')
                        .map(|i| from[i + 1..].trim_end_matches('>').trim().to_string())
                        .unwrap_or_else(|| from.clone()),
                    sender_name: None,
                    sender_avatar_url: None,
                    body: msg.text_body().or(msg.snippet.clone()),
                    timestamp: msg
                        .internal_date
                        .as_deref()
                        .and_then(|d| d.parse().ok())
                        .map(|ms: i64| ms / 1000)
                        .unwrap_or(0),
                    synced_at: None,
                    is_archived: false,
                    is_saved: false,
                    reply_to_id: None,
                    media_type: None,
                    metadata: None,
                    context_id: Some(format!("{}-thread-{}", connection_id, thread_id)),
                    context: None,
                };
                db.upsert_message(&message).unwrap();
            }
        }
        page_token = resp.next_page_token;
        if page_token.is_none() {
            break;
        }
    }

    let history_id = db.get_sync_state(config_id, "history_id").unwrap();
    assert_eq!(history_id, Some("12345".to_string()));

    let msg = db
        .get_message("test@example.com-m1")
        .unwrap()
        .expect("message should be stored");
    assert_eq!(msg.external_id, "m1");
    assert_eq!(msg.body.as_deref(), Some("Hello World"));
}

#[tokio::test]
async fn incremental_sync_uses_history_id() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/history"))
        .and(query_param("startHistoryId", "12345"))
        .and(query_param("labelId", "INBOX"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "history": [{
                "messagesAdded": [{
                    "message": {"id": "m2", "threadId": "t2"}
                }]
            }],
            "historyId": "12346"
        })))
        .mount(&server)
        .await;

    let full_message = serde_json::json!({
        "id": "m2",
        "threadId": "t2",
        "snippet": "New message",
        "internalDate": "1741700001000",
        "labelIds": ["INBOX"],
        "payload": {
            "mimeType": "text/plain",
            "headers": [
                {"name": "From", "value": "other@example.com"},
                {"name": "Subject", "value": "Re: Test"},
                {"name": "Date", "value": "Wed, 11 Mar 2026 10:01:00 +0000"}
            ],
            "body": {"data": "TmV3IG1lc3NhZ2U=", "size": 11}
        }
    });

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/m2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(full_message))
        .mount(&server)
        .await;

    let api = GmailApiClient::with_base_url("test-token", &server.uri());
    let db = Database::open_in_memory().unwrap();
    db.set_sync_state("test-gmail", "history_id", "12345")
        .unwrap();

    let config_id = "test-gmail";
    let history_id = db.get_sync_state(config_id, "history_id").unwrap();
    let history_id = history_id.expect("history_id should be set");

    let resp = api.list_history(&history_id, Some("INBOX")).await.unwrap();

    if let Some(records) = resp.history {
        for record in &records {
            if let Some(added) = &record.messages_added {
                for item in added {
                    let msg = api.get_message(&item.message.id).await.unwrap();
                    let msg_id = msg.id.as_deref().unwrap_or("");
                    let thread_id = msg.thread_id.as_deref().unwrap_or(msg_id);
                    let connection_id = "test-gmail".to_string();
                    let conv_id = format!("{}-{}", connection_id, thread_id);

                    let conversation = Conversation {
                        id: conv_id.clone(),
                        connection_id: connection_id.clone(),
                        connector: "gmail".into(),
                        external_id: thread_id.to_string(),
                        name: Some(
                            msg.get_header("Subject")
                                .unwrap_or_else(|| "(no subject)".into()),
                        ),
                        kind: ConversationKind::Thread,
                        last_message_at: msg
                            .internal_date
                            .as_deref()
                            .and_then(|d| d.parse().ok())
                            .map(|ms: i64| ms / 1000),
                        unread_count: 0,
                        is_muted: false,
                        metadata: None,
                    };
                    db.upsert_conversation(&conversation).unwrap();

                    let from = msg.get_header("From").unwrap_or_default();
                    let message = Message {
                        id: format!("{}-{}", connection_id, msg_id),
                        conversation_id: conv_id.clone(),
                        connection_id: connection_id.clone(),
                        connector: "gmail".into(),
                        external_id: msg_id.to_string(),
                        sender: from
                            .find('<')
                            .map(|i| from[i + 1..].trim_end_matches('>').trim().to_string())
                            .unwrap_or_else(|| from.clone()),
                        sender_name: None,
                        sender_avatar_url: None,
                        body: msg.text_body().or(msg.snippet.clone()),
                        timestamp: msg
                            .internal_date
                            .as_deref()
                            .and_then(|d| d.parse().ok())
                            .map(|ms: i64| ms / 1000)
                            .unwrap_or(0),
                        synced_at: None,
                        is_archived: false,
                        is_saved: false,
                        reply_to_id: None,
                        media_type: None,
                        metadata: None,
                        context_id: Some(format!("{}-thread-{}", connection_id, thread_id)),
                        context: None,
                    };
                    db.upsert_message(&message).unwrap();
                }
            }
        }
    }

    if let Some(new_id) = resp.history_id {
        db.set_sync_state(config_id, "history_id", &new_id).unwrap();
    }

    let updated = db.get_sync_state(config_id, "history_id").unwrap();
    assert_eq!(updated, Some("12346".to_string()));

    let msg = db
        .get_message("test-gmail-m2")
        .unwrap()
        .expect("message should be stored");
    assert_eq!(msg.external_id, "m2");
    assert_eq!(msg.body.as_deref(), Some("New message"));
}

#[tokio::test]
async fn initial_sync_respects_max_pages() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "messages": [{"id": "m1", "threadId": "t1"}],
            "nextPageToken": "next"
        })))
        .expect(5)
        .named("list_messages pages")
        .mount(&server)
        .await;

    let api = GmailApiClient::with_base_url("test-token", &server.uri());

    let max_pages: u64 = 5;
    let mut page_token: Option<String> = None;
    let mut page_count = 0u64;

    while page_count < max_pages {
        let resp = api
            .list_messages(100, page_token.as_deref(), Some(&["INBOX"]), None)
            .await
            .unwrap();
        page_count += 1;
        page_token = resp.next_page_token;
        if page_token.is_none() {
            break;
        }
    }

    assert_eq!(page_count, 5);
    drop(server);
}

// ---------------------------------------------------------------------------
// refresh_inbox / incremental_sync — INBOX reconciliation
// ---------------------------------------------------------------------------

fn full_inbox_message(id: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "threadId": "t1",
        "snippet": "Hi",
        "internalDate": "1741700000000",
        "labelIds": ["INBOX"],
        "payload": {
            "mimeType": "text/plain",
            "headers": [
                {"name": "From", "value": "sender@example.com"},
                {"name": "Subject", "value": "Subj"},
                {"name": "Date", "value": "Wed, 11 Mar 2026 10:00:00 +0000"}
            ],
            "body": {"data": "SGk", "size": 2}
        }
    })
}

fn seed_gmail_message_in(db: &Database, ext_id: &str, thread_id: &str, is_archived: bool) {
    let connection_id = "test-gmail";
    let conversation = Conversation {
        id: format!("{connection_id}-{thread_id}"),
        connection_id: connection_id.into(),
        connector: "gmail".into(),
        external_id: thread_id.into(),
        name: Some("Seed thread".into()),
        kind: ConversationKind::Thread,
        last_message_at: None,
        unread_count: 0,
        is_muted: false,
        metadata: None,
    };
    db.upsert_conversation(&conversation).unwrap();

    let msg = Message {
        id: format!("{connection_id}-{ext_id}"),
        conversation_id: format!("{connection_id}-{thread_id}"),
        connection_id: connection_id.into(),
        connector: "gmail".into(),
        external_id: ext_id.into(),
        sender: "x@example.com".into(),
        sender_name: None,
        sender_avatar_url: None,
        body: None,
        timestamp: 0,
        synced_at: None,
        is_archived,
        is_saved: false,
        reply_to_id: None,
        media_type: None,
        metadata: None,
        context_id: Some(format!("{connection_id}-thread-{thread_id}")),
        context: None,
    };
    db.upsert_message(&msg).unwrap();
}

fn test_connector() -> GmailConnector {
    GmailConnector::new(
        "test-gmail",
        None,
        std::path::Path::new("/tmp/void-gmail-test"),
        60,
    )
}

/// Regression (issue #63): `void inbox` must mirror Gmail's INBOX label.
/// The refresh must list the *complete* INBOX (no `newer_than:7d` filter) and
/// reconcile local `is_archived` both ways: un-archive INBOX mail that was
/// locally archived, archive mail whose INBOX label is gone.
#[tokio::test]
async fn refresh_inbox_reconciles_complete_inbox_without_date_filter() {
    let server = MockServer::start().await;

    // The absence of the `q` matcher is the point: any query filter (e.g.
    // `newer_than:7d`) would break reconciliation for older INBOX mail.
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .and(query_param_is_missing("q"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "messages": [
                {"id": "old1", "threadId": "t1"},
                {"id": "new2", "threadId": "t2"}
            ]
        })))
        .mount(&server)
        .await;

    // `new2` is INBOX-labeled but unknown locally → must be fetched in full.
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/new2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(full_inbox_message("new2")))
        .mount(&server)
        .await;

    let api = GmailApiClient::with_base_url("test-token", &server.uri());
    let db = Database::open_in_memory().unwrap();
    // Simulated drift: `old1` is still in Gmail INBOX but locally archived
    // (the old 7d-window reconcile did this); `gone1` lost its INBOX label.
    seed_gmail_message_in(&db, "old1", "t1", true);
    seed_gmail_message_in(&db, "gone1", "t9", false);

    let connector = test_connector();
    connector.refresh_inbox_with_api(&db, &api).await.unwrap();

    let old1 = db.get_message("test-gmail-old1").unwrap().unwrap();
    assert!(!old1.is_archived, "INBOX message must be un-archived");

    let gone1 = db.get_message("test-gmail-gone1").unwrap().unwrap();
    assert!(gone1.is_archived, "non-INBOX message must be archived");

    let new2 = db
        .get_message("test-gmail-new2")
        .unwrap()
        .expect("new2 stored");
    assert!(!new2.is_archived, "new INBOX message stored un-archived");
}

/// Regression (issue #63): an expired historyId (Gmail returns 404) used to
/// fail silently forever. It must trigger a full INBOX refresh and resume
/// incremental sync from a fresh historyId.
#[tokio::test]
async fn incremental_sync_history_expired_falls_back_to_inbox_refresh() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/history"))
        .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
            "error": {"code": 404, "message": "HistoryId is invalid."}
        })))
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/profile"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "emailAddress": "test@example.com",
            "historyId": "99999"
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "messages": [{"id": "still1", "threadId": "t1"}]
        })))
        .mount(&server)
        .await;

    let api = GmailApiClient::with_base_url("test-token", &server.uri());
    let db = Database::open_in_memory().unwrap();
    db.set_sync_state("test-gmail", "history_id", "12345")
        .unwrap();
    seed_gmail_message_in(&db, "gone1", "t9", false);
    seed_gmail_message_in(&db, "still1", "t1", true);

    let connector = test_connector();
    connector
        .incremental_sync_with_api(&db, &api)
        .await
        .unwrap();

    let gone1 = db.get_message("test-gmail-gone1").unwrap().unwrap();
    assert!(gone1.is_archived, "archive state reconciled with Gmail");

    let still1 = db.get_message("test-gmail-still1").unwrap().unwrap();
    assert!(!still1.is_archived, "INBOX message un-archived");

    let history_id = db.get_sync_state("test-gmail", "history_id").unwrap();
    assert_eq!(history_id, Some("99999".to_string()));
}

fn history_response(record: serde_json::Value) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "history": [record],
        "historyId": "200"
    }))
}

fn archived(db: &Database, id: &str) -> bool {
    db.get_message(id).unwrap().expect(id).is_archived
}

async fn run_incremental(server: &MockServer, db: &Database) {
    db.set_sync_state("test-gmail", "history_id", "100")
        .unwrap();
    let api = GmailApiClient::with_base_url("test-token", &server.uri());
    test_connector()
        .incremental_sync_with_api(db, &api)
        .await
        .unwrap();
}

/// Gmail archives per thread: a thread stays in the inbox while one of its
/// messages is labelled INBOX. The refresh must unarchive every stored
/// message of such a thread, not only the ids listed.
#[tokio::test]
async fn refresh_inbox_unarchives_whole_thread() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "messages": [{"id": "reply", "threadId": "t1"}]
        })))
        .mount(&server)
        .await;

    let db = Database::open_in_memory().unwrap();
    seed_gmail_message_in(&db, "first", "t1", true);
    seed_gmail_message_in(&db, "reply", "t1", true);

    let api = GmailApiClient::with_base_url("test-token", &server.uri());
    test_connector()
        .refresh_inbox_with_api(&db, &api)
        .await
        .unwrap();

    for id in ["test-gmail-first", "test-gmail-reply"] {
        assert!(!archived(&db, id), "{id}");
    }
}

/// Bug 2: a message that gets INBOX after being added (e.g. a sent message
/// filed back into the inbox) was skipped because it was not in the store.
#[tokio::test]
async fn incremental_sync_stores_unknown_message_on_inbox_label_added() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/history"))
        .respond_with(history_response(serde_json::json!({
            "labelsAdded": [{"message": {"id": "fwd1", "threadId": "t1"}, "labelIds": ["INBOX"]}]
        })))
        .mount(&server)
        .await;
    let mut msg = full_inbox_message("fwd1");
    msg["labelIds"] = serde_json::json!(["SENT", "INBOX"]);
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/fwd1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(msg))
        .mount(&server)
        .await;

    let db = Database::open_in_memory().unwrap();
    run_incremental(&server, &db).await;

    let stored = db.get_message("test-gmail-fwd1").unwrap().expect("stored");
    assert!(!stored.is_archived);
    assert_eq!(stored.conversation_id, "test-gmail-t1");
}

/// Bug 1: an INBOX label added back to a known, locally archived message
/// (un-archive in the Gmail UI) must unarchive it and its thread. Upserts
/// alone never touch `is_archived` on existing rows.
#[tokio::test]
async fn incremental_sync_inbox_label_added_unarchives_thread() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/history"))
        .respond_with(history_response(serde_json::json!({
            "labelsAdded": [{"message": {"id": "m1", "threadId": "t1"}, "labelIds": ["INBOX"]}]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/m1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(full_inbox_message("m1")))
        .mount(&server)
        .await;

    let db = Database::open_in_memory().unwrap();
    seed_gmail_message_in(&db, "m1", "t1", true);
    seed_gmail_message_in(&db, "m0", "t1", true);
    run_incremental(&server, &db).await;

    assert!(!archived(&db, "test-gmail-m1"));
    assert!(!archived(&db, "test-gmail-m0"));
}

/// Losing INBOX on one message archives the thread only once no message of
/// the thread carries INBOX any more.
#[tokio::test]
async fn incremental_sync_inbox_label_removed_checks_whole_thread() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/history"))
        .respond_with(history_response(serde_json::json!({
            "labelsRemoved": [
                {"message": {"id": "a1", "threadId": "ta"}, "labelIds": ["INBOX"]},
                {"message": {"id": "b1", "threadId": "tb"}, "labelIds": ["INBOX"]}
            ]
        })))
        .mount(&server)
        .await;
    // Thread `ta` still has a newer INBOX message; `tb` is fully archived.
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/threads/ta"))
        .and(query_param("format", "minimal"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "ta",
            "messages": [
                {"id": "a1", "threadId": "ta", "labelIds": []},
                {"id": "a2", "threadId": "ta", "labelIds": ["INBOX"]}
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/threads/tb"))
        .and(query_param("format", "minimal"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "tb",
            "messages": [{"id": "b1", "threadId": "tb", "labelIds": ["SENT"]}]
        })))
        .mount(&server)
        .await;

    let db = Database::open_in_memory().unwrap();
    seed_gmail_message_in(&db, "a1", "ta", false);
    seed_gmail_message_in(&db, "b1", "tb", false);
    run_incremental(&server, &db).await;

    assert!(!archived(&db, "test-gmail-a1"));
    assert!(archived(&db, "test-gmail-b1"));
}

/// Archiving must take the thread out of Gmail's inbox (older INBOX siblings
/// included) without archiving messages newer than the ones requested.
#[tokio::test]
async fn thread_archive_ids_include_older_inbox_siblings_only() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/threads/t1"))
        .and(query_param("format", "minimal"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "t1",
            "messages": [
                {"id": "old", "internalDate": "1000", "labelIds": ["INBOX"]},
                {"id": "sent", "internalDate": "1500", "labelIds": ["SENT"]},
                {"id": "target", "internalDate": "2000", "labelIds": ["INBOX"]},
                {"id": "newer", "internalDate": "3000", "labelIds": ["INBOX"]}
            ]
        })))
        .mount(&server)
        .await;

    let api = GmailApiClient::with_base_url("test-token", &server.uri());
    let mut ids = test_connector()
        .thread_archive_ids(&api, &["target"], "t1")
        .await;
    ids.sort();
    assert_eq!(ids, vec!["old".to_string(), "target".to_string()]);
}

#[tokio::test]
async fn thread_archive_ids_fall_back_to_requested_ids() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/threads/t1"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let api = GmailApiClient::with_base_url("test-token", &server.uri());
    let ids = test_connector()
        .thread_archive_ids(&api, &["target"], "t1")
        .await;
    assert_eq!(ids, vec!["target".to_string()]);
}

/// `void gmail thread <message id>` used to 404: the message id was sent
/// as-is to `threads.get`.
#[tokio::test]
async fn get_thread_resolves_message_id() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/threads/msg2"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let mut msg = full_inbox_message("msg2");
    msg["threadId"] = serde_json::json!("t1");
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/msg2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(msg))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/threads/t1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "t1",
            "messages": [full_inbox_message("msg1"), full_inbox_message("msg2")]
        })))
        .mount(&server)
        .await;

    let api = GmailApiClient::with_base_url("test-token", &server.uri());
    let thread = super::api_methods::get_thread_resolving_message_id(&api, "msg2")
        .await
        .unwrap();
    assert_eq!(thread.id.as_deref(), Some("t1"));
    assert_eq!(thread.messages.map(|m| m.len()), Some(2));
}

#[test]
fn parse_email_address_extracts_email() {
    assert_eq!(
        parse_email_address("Alice <alice@example.com>"),
        "alice@example.com"
    );
    assert_eq!(
        parse_email_address("\"Bob Smith\" <bob@example.com>"),
        "bob@example.com"
    );
    assert_eq!(
        parse_email_address("charlie@example.com"),
        "charlie@example.com"
    );
}

#[test]
fn parse_email_name_with_brackets() {
    assert_eq!(parse_email_name("Alice <alice@example.com>"), "Alice");
    assert_eq!(
        parse_email_name("\"Bob Smith\" <bob@example.com>"),
        "Bob Smith"
    );
    assert_eq!(
        parse_email_name("charlie@example.com"),
        "charlie@example.com"
    );
}

#[test]
fn compose_rfc2822_basic() {
    let raw = compose_rfc2822(
        "alice@example.com",
        "Test Subject",
        "Hello, Alice!",
        None,
        None,
    )
    .unwrap();
    assert!(raw.contains("To: alice@example.com"));
    assert!(raw.contains("Subject: Test Subject"));
    // "Hello, Alice!" in Base64
    assert!(raw.contains("SGVsbG8sIEFsaWNlIQ=="));
}

#[test]
fn compose_rfc2822_includes_cc_and_bcc_before_subject() {
    let raw = compose_rfc2822_ex(
        ComposeRecipients {
            to: "alice@example.com",
            cc: Some("billing@example.com, legal@example.com"),
            bcc: Some("audit@example.com"),
        },
        "Test Subject",
        "Hello",
        None,
        None,
        None,
    )
    .unwrap();
    let to_pos = raw.find("To: alice@example.com\r\n").expect("To");
    let cc_pos = raw
        .find("Cc: billing@example.com, legal@example.com\r\n")
        .expect("Cc");
    let bcc_pos = raw.find("Bcc: audit@example.com\r\n").expect("Bcc");
    let subject_pos = raw.find("Subject: Test Subject\r\n").expect("Subject");
    assert!(to_pos < cc_pos && cc_pos < bcc_pos && bcc_pos < subject_pos);
    // Empty/whitespace cc/bcc omitted
    let raw2 = compose_rfc2822_ex(
        ComposeRecipients {
            to: "a@b.com",
            cc: Some("  "),
            bcc: None,
        },
        "S",
        "B",
        None,
        None,
        None,
    )
    .unwrap();
    assert!(!raw2.contains("Cc:"));
    assert!(!raw2.contains("Bcc:"));
}

#[test]
fn compose_rfc2822_rejects_header_injection_in_address_fields() {
    let err = compose_rfc2822_ex(
        ComposeRecipients {
            to: "alice@example.com\r\nBcc: evil@evil.com",
            cc: None,
            bcc: None,
        },
        "S",
        "B",
        None,
        None,
        None,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("invalid To"),
        "unexpected error: {err}"
    );

    let err = compose_rfc2822_ex(
        ComposeRecipients {
            to: "alice@example.com",
            cc: Some("billing@example.com\nBcc: evil@evil.com"),
            bcc: None,
        },
        "S",
        "B",
        None,
        None,
        None,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("invalid Cc"),
        "unexpected error: {err}"
    );

    let err = compose_rfc2822_ex(
        ComposeRecipients {
            to: "alice@example.com",
            cc: None,
            bcc: Some("audit@example.com\rX-Injected: yes"),
        },
        "S",
        "B",
        None,
        None,
        None,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("invalid Bcc"),
        "unexpected error: {err}"
    );
}

#[test]
fn compose_rfc2822_with_attachment_creates_multipart() {
    let dir = std::env::temp_dir();
    let name = format!("void_gmail_test_{}.txt", uuid::Uuid::new_v4());
    let path = dir.join(&name);
    std::fs::write(&path, "test content").unwrap();
    let result = compose_rfc2822_with_attachment(
        ComposeRecipients::to_only("a@b.com"),
        "Subj",
        "body",
        &path,
        None,
        None,
        None,
    )
    .unwrap();
    std::fs::remove_file(&path).ok();
    assert!(result.contains("void_boundary_001"));
    assert!(result.contains("Content-Type: multipart/mixed"));
    assert!(result.contains("Content-Transfer-Encoding: base64"));
    assert!(result.contains("dGVzdCBjb250ZW50"));
    assert!(result.contains(&name));
    assert!(result.contains("To: a@b.com"));
    assert!(result.contains("Subject: Subj"));
    assert!(result.contains("Content-Disposition: attachment"));
}

#[test]
fn compose_rfc2822_with_attachment_includes_cc_and_bcc_before_subject() {
    let dir = std::env::temp_dir();
    let name = format!("void_gmail_test_{}.txt", uuid::Uuid::new_v4());
    let path = dir.join(&name);
    std::fs::write(&path, "attach").unwrap();
    let result = compose_rfc2822_with_attachment(
        ComposeRecipients {
            to: "alice@example.com",
            cc: Some("billing@example.com"),
            bcc: Some("audit@example.com"),
        },
        "Subj",
        "body",
        &path,
        None,
        None,
        None,
    )
    .unwrap();
    std::fs::remove_file(&path).ok();
    let to_pos = result.find("To: alice@example.com\r\n").expect("To");
    let cc_pos = result.find("Cc: billing@example.com\r\n").expect("Cc");
    let bcc_pos = result.find("Bcc: audit@example.com\r\n").expect("Bcc");
    let subject_pos = result.find("Subject: Subj\r\n").expect("Subject");
    assert!(to_pos < cc_pos && cc_pos < bcc_pos && bcc_pos < subject_pos);
    assert!(result.contains("Content-Type: multipart/mixed"));
}

#[test]
fn compose_rfc2822_with_attachment_rejects_header_injection() {
    let dir = std::env::temp_dir();
    let name = format!("void_gmail_test_{}.txt", uuid::Uuid::new_v4());
    let path = dir.join(&name);
    std::fs::write(&path, "attach").unwrap();
    let err = compose_rfc2822_with_attachment(
        ComposeRecipients {
            to: "alice@example.com",
            cc: Some("ok@example.com\r\nBcc: evil@evil.com"),
            bcc: None,
        },
        "Subj",
        "body",
        &path,
        None,
        None,
        None,
    )
    .unwrap_err();
    std::fs::remove_file(&path).ok();
    assert!(
        err.to_string().contains("invalid Cc"),
        "unexpected error: {err}"
    );
}

#[test]
fn compose_rfc2822_with_attachment_uses_provided_mime_type() {
    let dir = std::env::temp_dir();
    let name = format!("void_gmail_test_{}.pdf", uuid::Uuid::new_v4());
    let path = dir.join(&name);
    std::fs::write(&path, "PDF bytes").unwrap();
    let result = compose_rfc2822_with_attachment(
        ComposeRecipients::to_only("x@y.com"),
        "Doc",
        "See attached",
        &path,
        Some("application/pdf"),
        None,
        None,
    )
    .unwrap();
    std::fs::remove_file(&path).ok();
    assert!(result.contains("Content-Type: application/pdf"));
}

#[test]
fn compose_rfc2822_encodes_non_ascii_subject() {
    let raw = compose_rfc2822("a@b.com", "Séjour — Réservation", "body", None, None).unwrap();
    assert!(raw.contains("Subject: =?UTF-8?B?"));
    assert!(!raw.contains("Séjour"));
}

#[test]
fn compose_rfc2822_ascii_subject_unchanged() {
    let raw = compose_rfc2822("a@b.com", "Hello World", "body", None, None).unwrap();
    assert!(raw.contains("Subject: Hello World"));
}

#[test]
fn compose_rfc2822_encodes_non_ascii_display_name_in_to() {
    // Regression: a raw UTF-8 display name written straight into a header is
    // only valid by convention. A strict receiver can reinterpret those bytes
    // as Latin-1, turning "Fèvre" into "FÃ¨vre". RFC 2047-encoding the name
    // (as we already do for Subject) avoids that ambiguity entirely.
    let raw = compose_rfc2822(
        "\"Zoé Le Fèvre\" <zoe@example.com>",
        "Subject",
        "body",
        None,
        None,
    )
    .unwrap();
    assert!(raw.contains("To: =?UTF-8?B?"));
    assert!(raw.contains("<zoe@example.com>"));
    assert!(!raw.contains("Fèvre"));
}

#[test]
fn compose_rfc2822_encodes_mixed_ascii_and_non_ascii_recipients() {
    let to = "\"Zoé Le Fèvre\" <zoe@example.com>, \
              Dave Smith <dave@example.com>, \
              Erin Jones <erin@example.com>";
    let raw = compose_rfc2822(to, "Subject", "body", None, None).unwrap();
    let to_line = raw.lines().find(|l| l.starts_with("To:")).expect("To line");
    assert!(to_line.contains("=?UTF-8?B?"));
    assert!(to_line.contains("<zoe@example.com>"));
    // Recipients whose display name is already ASCII are left untouched.
    assert!(to_line.contains("Dave Smith <dave@example.com>"));
    assert!(to_line.contains("Erin Jones <erin@example.com>"));
    assert!(!to_line.contains("Fèvre"));
}

#[test]
fn compose_rfc2822_ascii_recipients_unchanged() {
    let raw = compose_rfc2822(
        "Alice Smith <alice@example.com>, bob@example.com",
        "Subject",
        "body",
        None,
        None,
    )
    .unwrap();
    assert!(raw.contains("To: Alice Smith <alice@example.com>, bob@example.com\r\n"));
}

#[test]
fn compose_rfc2822_encodes_non_ascii_cc_and_bcc() {
    let raw = compose_rfc2822_ex(
        ComposeRecipients {
            to: "alice@example.com",
            cc: Some("\"Aurélie Durand\" <aurelie@example.com>"),
            bcc: Some("\"René Léger\" <rene@example.com>"),
        },
        "Subject",
        "body",
        None,
        None,
        None,
    )
    .unwrap();
    let cc_line = raw.lines().find(|l| l.starts_with("Cc:")).expect("Cc line");
    let bcc_line = raw
        .lines()
        .find(|l| l.starts_with("Bcc:"))
        .expect("Bcc line");
    assert!(cc_line.contains("=?UTF-8?B?"));
    assert!(!cc_line.contains("Aurélie"));
    assert!(bcc_line.contains("=?UTF-8?B?"));
    assert!(!bcc_line.contains("René"));
}

#[test]
fn compose_rfc2822_encodes_bare_non_ascii_address_with_no_name() {
    // No `<addr>` delimiter at all: the whole entry is treated as a display
    // name and encoded rather than left as raw non-ASCII bytes in the header.
    let raw = compose_rfc2822("Renée Costa", "Subject", "body", None, None).unwrap();
    assert!(raw.contains("To: =?UTF-8?B?"));
    assert!(!raw.contains("Renée"));
}

#[test]
fn compose_rfc2822_display_name_comma_not_split_when_quoted() {
    // A comma inside a quoted display name must not be mistaken for the
    // address-list separator, even when the name is also non-ASCII.
    let to = "\"Le Fèvre, Zoé\" <zoe@example.com>, Bob <bob@example.com>";
    let raw = compose_rfc2822(to, "Subject", "body", None, None).unwrap();
    let to_line = raw.lines().find(|l| l.starts_with("To:")).expect("To line");
    assert!(to_line.contains("=?UTF-8?B?"));
    assert!(to_line.contains("<zoe@example.com>"));
    assert!(to_line.contains("Bob <bob@example.com>"));
    assert!(!to_line.contains("Fèvre"));
    // Exactly two recipients: the quoted comma didn't create a bogus third entry.
    assert_eq!(to_line.matches('<').count(), 2);
}

#[test]
fn build_forward_body_uses_html_when_available() {
    let html = "<div><p>Hello <b>world</b></p></div>";
    let (body, is_html) = build_forward_body(
        Some("See below"),
        "Alice <alice@example.com>",
        "Mon, 1 Jan 2024 10:00:00 +0000",
        "Original subject",
        "bob@example.com",
        Some(html),
        Some("plain fallback"),
    );
    assert!(is_html);
    assert!(body.contains("gmail_quote"));
    assert!(body.contains("See below"));
    assert!(body.contains(html));
    assert!(!body.contains("plain fallback"));
}

#[test]
fn compose_rfc2822_ex_preserves_html_after_plain_forward_header() {
    let (body, is_html) = build_forward_body(
        None,
        "Alice",
        "Date",
        "Subject",
        "bob@example.com",
        Some("<table><tr><td>Cell</td></tr></table>"),
        None,
    );
    assert!(is_html);
    let raw = compose_rfc2822_ex(
        ComposeRecipients::to_only("a@b.com"),
        "Fwd: Subj",
        &body,
        None,
        None,
        Some(is_html),
    )
    .unwrap();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(
            raw.split("\r\n\r\n")
                .nth(1)
                .unwrap()
                .replace("\r\n", "")
                .as_bytes(),
        )
        .unwrap();
    let decoded = String::from_utf8(decoded).unwrap();
    assert!(decoded.contains("<table>"));
    assert!(decoded.contains("<td>Cell</td>"));
    assert!(!decoded.contains("<t<br>"));
    assert!(!decoded.contains("<br><td>"));
}

#[test]
fn html_to_markdown_strips_tags() {
    let md = html_to_markdown("<p>Hello <b>world</b></p>");
    assert!(md.contains("Hello"));
    assert!(md.contains("**world**"));
    assert!(!md.contains("<p>"));
    assert!(!md.contains("<b>"));
}

#[test]
fn html_to_markdown_preserves_links() {
    let md = html_to_markdown(r#"<p>Click <a href="https://example.com">here</a></p>"#);
    assert!(md.contains("[here](https://example.com)"));
}

#[test]
fn html_to_markdown_preserves_headings() {
    let md = html_to_markdown("<h1>Title</h1><h2>Subtitle</h2>");
    assert!(md.contains("# Title"));
    assert!(md.contains("## Subtitle"));
}

#[test]
fn html_to_markdown_handles_lists() {
    let md = html_to_markdown("<ul><li>Item 1</li><li>Item 2</li></ul>");
    assert!(md.contains("Item 1"));
    assert!(md.contains("Item 2"));
}

#[test]
fn html_to_markdown_real_email() {
    let html = r#"
    <html>
    <body>
        <div style="font-family:Arial">
            <p>Hi Maxime,</p>
            <p>Your order <b>#12345</b> has been shipped.</p>
            <p>Track it <a href="https://track.example.com/12345">here</a>.</p>
            <br>
            <p>Thanks,<br>The Team</p>
        </div>
    </body>
    </html>
    "#;
    let md = html_to_markdown(html);
    assert!(md.contains("Hi Maxime"));
    assert!(md.contains("**#12345**"));
    assert!(md.contains("has been shipped"));
    assert!(md.contains("[here](https://track.example.com/12345)"));
    assert!(md.contains("Thanks"));
    assert!(!md.contains("<div"));
    assert!(!md.contains("font-family"));
}

#[test]
fn html_to_markdown_empty() {
    let md = html_to_markdown("");
    assert!(md.trim().is_empty());
}

#[test]
fn looks_like_html_detects_doctype() {
    assert!(looks_like_html(
        "<!DOCTYPE html><html><body>Hi</body></html>"
    ));
    assert!(looks_like_html("  <!DOCTYPE html>\n<html>"));
}

#[test]
fn looks_like_html_detects_html_tag() {
    assert!(looks_like_html("<html><body>Hello</body></html>"));
    assert!(looks_like_html("<HTML><BODY>Hello</BODY></HTML>"));
}

#[test]
fn looks_like_html_detects_div_table_body() {
    assert!(looks_like_html("<div class=\"wrapper\">Content</div>"));
    assert!(looks_like_html("<table><tr><td>cell</td></tr></table>"));
    assert!(looks_like_html("<body>hello</body>"));
}

#[test]
fn looks_like_html_plain_text_is_false() {
    assert!(!looks_like_html("Hello, this is a plain text email."));
    assert!(!looks_like_html("Hi Maxime,\n\nSee you tomorrow.\nAlice"));
    assert!(!looks_like_html(""));
}

#[test]
fn looks_like_html_ignores_bare_br_and_anchor() {
    // Sync/display keeps the stricter check — bare tags stay verbatim.
    assert!(!looks_like_html("Hi,<br><br>Thanks"));
    assert!(!looks_like_html(
        "See <a href=\"https://example.com\">link</a>"
    ));
}

#[test]
fn looks_like_html_for_compose_detects_br_and_anchor() {
    assert!(looks_like_html_for_compose("Hi,<br><br>Thanks"));
    assert!(looks_like_html_for_compose(
        "See <a href=\"https://example.com\">link</a>"
    ));
    assert!(looks_like_html_for_compose("<div>Hi</div>"));
    assert!(!looks_like_html_for_compose("plain text only"));
}

#[test]
fn append_gmail_signature_skips_empty() {
    assert_eq!(append_gmail_signature("Hello", ""), "Hello");
    assert_eq!(append_gmail_signature("Hello", "   "), "Hello");
}

#[test]
fn append_gmail_signature_converts_plain_and_wraps() {
    let out = append_gmail_signature("Hi\nthere", "<b>Best</b>");
    assert!(out.contains("Hi<br>\nthere"));
    assert!(out.contains("gmail_signature"));
    assert!(out.contains("<b>Best</b>"));
}

#[test]
fn append_gmail_signature_preserves_html_body() {
    let out = append_gmail_signature("<div>Hi</div>", "<i>Sig</i>");
    assert!(out.starts_with("<div>Hi</div>"));
    assert!(out.contains("<i>Sig</i>"));
}

#[test]
fn apply_signature_to_forward_inserts_before_quote() {
    let body = concat!(
        "<div dir=\"ltr\">FYI</div><br><br>",
        "<div class=\"gmail_quote\">",
        "<div dir=\"ltr\" class=\"gmail_attr\">---------- Forwarded message ---------</div>",
        "</div>"
    );
    let (out, is_html) = apply_signature_to_forward(body, true, "<b>Best</b>");
    assert!(is_html);
    assert!(out.contains("gmail_signature"));
    assert!(out.contains("<b>Best</b>"));
    let sig_idx = out.find("gmail_signature").unwrap();
    let quote_idx = out.find("gmail_quote").unwrap();
    assert!(sig_idx < quote_idx, "signature should precede quote block");
}

#[test]
fn apply_signature_to_forward_appends_when_no_quote() {
    let (out, is_html) = apply_signature_to_forward("Hello", false, "<b>Sig</b>");
    assert!(is_html);
    assert!(out.contains("Hello"));
    assert!(out.contains("gmail_signature"));
    assert!(out.contains("<b>Sig</b>"));
}

#[test]
fn compose_signature_from_flags() {
    assert_eq!(
        ComposeSignature::from_flags(false, None),
        ComposeSignature::None
    );
    assert_eq!(
        ComposeSignature::from_flags(false, Some("a@example.com")),
        ComposeSignature::None
    );
    assert_eq!(
        ComposeSignature::from_flags(true, None),
        ComposeSignature::Default
    );
    assert_eq!(
        ComposeSignature::from_flags(true, Some("a@example.com")),
        ComposeSignature::From("a@example.com")
    );
}

#[test]
fn compose_signature_send_as_email() {
    assert_eq!(ComposeSignature::None.send_as_email(), None);
    assert_eq!(ComposeSignature::Default.send_as_email(), None);
    assert_eq!(
        ComposeSignature::From("a@example.com").send_as_email(),
        Some("a@example.com")
    );
}

#[test]
fn gmail_url_formats_correctly() {
    let url = GmailConnector::gmail_url("thread123");
    assert_eq!(url, "https://mail.google.com/mail/u/0/#inbox/thread123");
}

// ---------------------------------------------------------------------------
// build_reply_all_recipients
// ---------------------------------------------------------------------------

#[test]
fn reply_all_includes_sender_excludes_own() {
    let msg = make_message("alice@example.com", "me@example.com", None);
    let result = build_reply_all_recipients(&msg, "me@example.com");
    assert_eq!(result, "alice@example.com");
}

#[test]
fn reply_all_includes_all_to_recipients() {
    let msg = make_message("alice@example.com", "me@example.com, bob@example.com", None);
    let result = build_reply_all_recipients(&msg, "me@example.com");
    assert!(result.contains("alice@example.com"), "should include From");
    assert!(
        result.contains("bob@example.com"),
        "should include other To"
    );
    assert!(
        !result.contains("me@example.com"),
        "should exclude own address"
    );
}

#[test]
fn reply_all_includes_cc_recipients() {
    let msg = make_message(
        "alice@example.com",
        "me@example.com",
        Some("carol@example.com, dave@example.com"),
    );
    let result = build_reply_all_recipients(&msg, "me@example.com");
    assert!(result.contains("alice@example.com"));
    assert!(result.contains("carol@example.com"));
    assert!(result.contains("dave@example.com"));
    assert!(!result.contains("me@example.com"));
}

#[test]
fn reply_all_deduplicates_addresses() {
    // alice appears in both From and To
    let msg = make_message(
        "alice@example.com",
        "alice@example.com, me@example.com",
        None,
    );
    let result = build_reply_all_recipients(&msg, "me@example.com");
    let count = result.matches("alice@example.com").count();
    assert_eq!(count, 1, "alice should appear only once");
}

#[test]
fn reply_all_preserves_display_names() {
    let msg = make_message("Alice Smith <alice@example.com>", "me@example.com", None);
    let result = build_reply_all_recipients(&msg, "me@example.com");
    assert_eq!(result, "Alice Smith <alice@example.com>");
}

#[test]
fn reply_all_own_exclusion_is_case_insensitive() {
    let msg = make_message("alice@example.com", "ME@EXAMPLE.COM", None);
    let result = build_reply_all_recipients(&msg, "me@example.com");
    assert!(
        !result.contains("ME@EXAMPLE.COM"),
        "own address excluded regardless of case"
    );
    assert!(result.contains("alice@example.com"));
}

#[test]
fn reply_all_empty_when_only_own_address() {
    let msg = make_message("me@example.com", "me@example.com", None);
    let result = build_reply_all_recipients(&msg, "me@example.com");
    assert!(
        result.is_empty(),
        "no recipients left when own address is the only one"
    );
}

// ---------------------------------------------------------------------------
// GmailApiClient::create_draft (low-level)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn api_create_draft_posts_raw_message() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/drafts"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "draft1",
            "message": { "id": "m1", "threadId": "t1" }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let api = GmailApiClient::with_base_url("test-token", &server.uri());
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode("To: alice@example.com\r\nSubject: Test\r\n\r\nBody".as_bytes());

    let draft = api.create_draft(&raw, Some("t1")).await.unwrap();
    assert_eq!(draft.id.as_deref(), Some("draft1"));
}

#[tokio::test]
async fn api_create_draft_without_thread_id() {
    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/drafts"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "draft2",
            "message": { "id": "m2" }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let api = GmailApiClient::with_base_url("test-token", &server.uri());
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode("To: bob@example.com\r\nSubject: No thread\r\n\r\nHi".as_bytes());

    let draft = api.create_draft(&raw, None).await.unwrap();
    assert_eq!(draft.id.as_deref(), Some("draft2"));
}

// ---------------------------------------------------------------------------
// create_draft_with_api — thread_id auto-derivation
// ---------------------------------------------------------------------------

/// When --reply-to is given, the draft must be associated with the original
/// message's thread (threadId forwarded in the API request body).
#[tokio::test]
async fn create_draft_derives_thread_id_from_reply_to_message() {
    let server = MockServer::start().await;

    // Original message returned when fetching the reply-to ID.
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/msg1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "msg1",
            "threadId": "thread_abc",
            "payload": {
                "headers": [
                    {"name": "From", "value": "alice@example.com"},
                    {"name": "To",   "value": "me@example.com"}
                ]
            }
        })))
        .mount(&server)
        .await;

    // Verify the draft creation request includes the derived threadId.
    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/drafts"))
        .and(wiremock::matchers::body_partial_json(serde_json::json!({
            "message": { "threadId": "thread_abc" }
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "draft99",
            "message": { "id": "new_msg", "threadId": "thread_abc" }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let api = GmailApiClient::with_base_url("test-token", &server.uri());
    let draft = create_draft_with_api(
        &api,
        "me@example.com",
        DraftRecipients {
            to: Some("alice@example.com"),
            cc: None,
            bcc: None,
        },
        "Re: Hello",
        "Thanks!",
        Some("msg1"),
        &[],
    )
    .await
    .unwrap();

    assert_eq!(draft.id.as_deref(), Some("draft99"));
}

/// When --to is omitted, recipients are auto-derived reply-all from the
/// original message AND the thread_id is still forwarded correctly.
#[tokio::test]
async fn create_draft_derives_thread_id_and_recipients_together() {
    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/msg2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "msg2",
            "threadId": "thread_xyz",
            "payload": {
                "headers": [
                    {"name": "From", "value": "bob@example.com"},
                    {"name": "To",   "value": "me@example.com, carol@example.com"}
                ]
            }
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/drafts"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "draft88",
            "message": { "id": "new2", "threadId": "thread_xyz" }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let api = GmailApiClient::with_base_url("test-token", &server.uri());
    // to=None → should be auto-derived from msg headers
    let draft = create_draft_with_api(
        &api,
        "me@example.com",
        DraftRecipients {
            to: None,
            cc: None,
            bcc: None,
        },
        "Re: Chat",
        "Got it.",
        Some("msg2"),
        &[],
    )
    .await
    .unwrap();

    assert_eq!(draft.id.as_deref(), Some("draft88"));
}

/// Without --reply-to AND without --to, the call must return an error.
#[tokio::test]
async fn create_draft_errors_without_to_and_reply_to() {
    let server = MockServer::start().await;
    let api = GmailApiClient::with_base_url("test-token", &server.uri());

    let result = create_draft_with_api(
        &api,
        "me@example.com",
        DraftRecipients {
            to: None,
            cc: None,
            bcc: None,
        },
        "Subject",
        "Body",
        None,
        &[],
    )
    .await;

    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("--to is required"));
}

fn seed_gmail_store(db: &Database, body: &str) {
    db.upsert_conversation(&Conversation {
        id: "c1".into(),
        connection_id: "acct@gmail.com".into(),
        connector: "gmail".into(),
        external_id: "t1".into(),
        name: Some("Hello".into()),
        kind: ConversationKind::Thread,
        last_message_at: None,
        unread_count: 0,
        is_muted: false,
        metadata: None,
    })
    .unwrap();
    let mut metadata = serde_json::Map::new();
    metadata.insert("subject".into(), serde_json::json!("Hello"));
    metadata.insert("to".into(), serde_json::json!("me@example.com"));
    db.upsert_message(&Message {
        id: "c1-m1".into(),
        conversation_id: "c1".into(),
        connection_id: "acct@gmail.com".into(),
        connector: "gmail".into(),
        external_id: "m1".into(),
        sender: "a@b.com".into(),
        sender_name: Some("Ann".into()),
        sender_avatar_url: None,
        body: Some(body.into()),
        timestamp: 1_700_000_000,
        synced_at: None,
        is_archived: false,
        is_saved: false,
        reply_to_id: None,
        media_type: None,
        metadata: Some(serde_json::Value::Object(metadata)),
        context_id: None,
        context: None,
    })
    .unwrap();
}

fn list_one_message_mock() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "messages": [{"id": "m1", "threadId": "t1"}]
    }))
}

fn api_full_message() -> serde_json::Value {
    serde_json::json!({
        "id": "m1",
        "threadId": "t1",
        "snippet": "Hello",
        "internalDate": "1741700000000",
        "labelIds": ["INBOX"],
        "payload": {
            "mimeType": "text/plain",
            "headers": [
                {"name": "From", "value": "sender@example.com"},
                {"name": "Subject", "value": "Live"}
            ],
            "body": {"data": "SGVsbG8gV29ybGQ", "size": 11}
        }
    })
}

#[tokio::test]
async fn search_serves_complete_store_body_without_get_message() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(list_one_message_mock())
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/m1"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;

    let api = GmailApiClient::with_base_url("test-token", &server.uri());
    let db = Database::open_in_memory().unwrap();
    let body = "x".repeat(200);
    seed_gmail_store(&db, &body);

    let msgs = search_with_api(&api, Some(&db), &[], "in:inbox", 10)
        .await
        .unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].id.as_deref(), Some("m1"));
    assert_eq!(msgs[0].get_header("Subject").as_deref(), Some("Hello"));
    assert_eq!(msgs[0].text_body().as_deref(), Some(body.as_str()));
}

#[tokio::test]
async fn search_fetches_when_store_body_is_snippet() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(list_one_message_mock())
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/m1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(api_full_message()))
        .expect(1)
        .mount(&server)
        .await;

    let api = GmailApiClient::with_base_url("test-token", &server.uri());
    let db = Database::open_in_memory().unwrap();
    seed_gmail_store(&db, "tiny snippet");

    let msgs = search_with_api(&api, Some(&db), &[], "in:inbox", 10)
        .await
        .unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].get_header("Subject").as_deref(), Some("Live"));
}

#[tokio::test]
async fn search_live_skips_store() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(list_one_message_mock())
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/m1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(api_full_message()))
        .expect(1)
        .mount(&server)
        .await;

    let api = GmailApiClient::with_base_url("test-token", &server.uri());
    let db = Database::open_in_memory().unwrap();
    seed_gmail_store(&db, &"x".repeat(200));

    let msgs = search_with_api(&api, None, &[], "in:inbox", 10).await.unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].get_header("Subject").as_deref(), Some("Live"));
}

// ---------------------------------------------------------------------------
// Drafts listing
// ---------------------------------------------------------------------------

async fn mount_two_draft_pages(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/drafts"))
        .and(query_param_is_missing("pageToken"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "drafts": [
                {"id": "d1", "message": {"id": "m1", "threadId": "t1"}},
                {"id": "d2", "message": {"id": "m2", "threadId": "t2"}}
            ],
            "nextPageToken": "p2"
        })))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/drafts"))
        .and(query_param("pageToken", "p2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "drafts": [{"id": "d3", "message": {"id": "m3", "threadId": "t3"}}]
        })))
        .mount(server)
        .await;
}

#[tokio::test]
async fn list_draft_refs_paginates_without_fetching_drafts() {
    let server = MockServer::start().await;
    mount_two_draft_pages(&server).await;
    // Any per-draft fetch would hit this and fail the expectation.
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/drafts/d1"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;

    let api = GmailApiClient::with_base_url("test-token", &server.uri());
    let refs = list_draft_refs_with_api(&api, 100, None).await.unwrap();
    let ids: Vec<_> = refs
        .iter()
        .map(|r| {
            (
                r.id.as_str(),
                r.message.as_ref().unwrap().thread_id.as_str(),
            )
        })
        .collect();
    assert_eq!(ids, vec![("d1", "t1"), ("d2", "t2"), ("d3", "t3")]);
}

#[tokio::test]
async fn list_draft_refs_stops_at_max_and_passes_query() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/drafts"))
        .and(query_param("q", "to:alice"))
        .and(query_param("maxResults", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "drafts": [
                {"id": "d1", "message": {"id": "m1", "threadId": "t1"}},
                {"id": "d2", "message": {"id": "m2", "threadId": "t2"}}
            ],
            "nextPageToken": "more"
        })))
        .expect(1)
        .mount(&server)
        .await;

    let api = GmailApiClient::with_base_url("test-token", &server.uri());
    let refs = list_draft_refs_with_api(&api, 2, Some("to:alice"))
        .await
        .unwrap();
    assert_eq!(refs.len(), 2);
}

#[tokio::test]
async fn list_drafts_fetches_metadata_in_list_order_and_keeps_failed_ones() {
    let server = MockServer::start().await;
    mount_two_draft_pages(&server).await;
    for (id, subject) in [("d1", "first"), ("d3", "third")] {
        Mock::given(method("GET"))
            .and(path(format!("/gmail/v1/users/me/drafts/{id}")))
            .and(query_param("format", "metadata"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": id,
                "message": {
                    "id": id.replace('d', "m"),
                    "threadId": id.replace('d', "t"),
                    "snippet": format!("{subject} snippet"),
                    "payload": {"headers": [
                        {"name": "To", "value": "alice@example.com"},
                        {"name": "Subject", "value": subject}
                    ]}
                }
            })))
            .mount(&server)
            .await;
    }
    // d2 cannot be fetched: it must still be listed, with its ids.
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/drafts/d2"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    let api = GmailApiClient::with_base_url("test-token", &server.uri());
    let drafts = list_drafts_with_api(&api, 100, None).await.unwrap();

    let ids: Vec<_> = drafts.iter().map(|d| d.id.as_deref().unwrap()).collect();
    assert_eq!(ids, vec!["d1", "d2", "d3"]);
    let subject = |i: usize| {
        drafts[i]
            .message
            .as_ref()
            .and_then(|m| m.get_header("Subject"))
    };
    assert_eq!(subject(0).as_deref(), Some("first"));
    assert_eq!(subject(1), None);
    assert_eq!(subject(2).as_deref(), Some("third"));
    let m2 = drafts[1].message.as_ref().unwrap();
    assert_eq!(m2.id.as_deref(), Some("m2"));
    assert_eq!(m2.thread_id.as_deref(), Some("t2"));
}

// ---------------------------------------------------------------------------
// Recipients (#119)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sync_stores_recipients_and_search_serves_them_from_store() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/history"))
        .respond_with(history_response(serde_json::json!({
            "messagesAdded": [{"message": {"id": "r1", "threadId": "t1"}}]
        })))
        .mount(&server)
        .await;
    let mut msg = full_inbox_message("r1");
    msg["payload"]["headers"] = serde_json::json!([
        {"name": "From", "value": "Remi <remi@example.com>"},
        {"name": "To", "value": "Maxime <me@example.com>, David <david@example.com>"},
        {"name": "Cc", "value": "Guillaume <g@example.com>, Jihad <j@example.com>"},
        {"name": "Subject", "value": "Subj"}
    ]);
    // HTML marks the stored body as complete, so the later search is served
    // from the store.
    msg["payload"]["mimeType"] = serde_json::json!("text/html");
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/r1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(msg))
        .expect(1)
        .mount(&server)
        .await;

    let db = Database::open_in_memory().unwrap();
    run_incremental(&server, &db).await;

    let stored = db.get_message("test-gmail-r1").unwrap().expect("stored");
    let meta = stored.metadata.expect("metadata");
    assert_eq!(
        meta["to"],
        "Maxime <me@example.com>, David <david@example.com>"
    );
    assert_eq!(
        meta["cc"],
        "Guillaume <g@example.com>, Jihad <j@example.com>"
    );

    let gm = super::store::gmail_message_from_store(
        &db.get_message("test-gmail-r1").unwrap().unwrap(),
        "t1",
    );
    assert_eq!(
        gm.get_header("Cc").as_deref(),
        Some("Guillaume <g@example.com>, Jihad <j@example.com>")
    );
    assert_eq!(
        build_reply_all_recipients(&gm, "me@example.com"),
        "Remi <remi@example.com>, David <david@example.com>, Guillaume <g@example.com>, Jihad <j@example.com>"
    );
}

#[tokio::test]
async fn search_fetches_when_store_row_predates_recipients() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages"))
        .respond_with(list_one_message_mock())
        .mount(&server)
        .await;
    let mut live = api_full_message();
    live["payload"]["headers"] = serde_json::json!([
        {"name": "From", "value": "sender@example.com"},
        {"name": "To", "value": "me@example.com, other@example.com"},
        {"name": "Cc", "value": "cc@example.com"},
        {"name": "Subject", "value": "Live"}
    ]);
    Mock::given(method("GET"))
        .and(path("/gmail/v1/users/me/messages/m1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(live))
        .expect(1)
        .mount(&server)
        .await;

    let api = GmailApiClient::with_base_url("test-token", &server.uri());
    let db = Database::open_in_memory().unwrap();
    seed_gmail_store(&db, &"x".repeat(200));
    // Simulate a row synced before recipients were stored.
    let mut row = db
        .find_message_by_connector_external_id(crate::CONNECTOR_ID, "m1")
        .unwrap()
        .unwrap();
    row.metadata
        .as_mut()
        .unwrap()
        .as_object_mut()
        .unwrap()
        .remove("to");
    db.upsert_message(&row).unwrap();

    let msgs = search_with_api(&api, Some(&db), &[], "in:inbox", 10)
        .await
        .unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].get_header("Cc").as_deref(), Some("cc@example.com"));
}

#[tokio::test]
async fn move_thread_to_inbox_adds_inbox_label_to_thread() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/gmail/v1/users/me/threads/t1/modify"))
        .and(wiremock::matchers::body_json(serde_json::json!({
            "addLabelIds": ["INBOX"],
            "removeLabelIds": [],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "t1"})))
        .expect(1)
        .mount(&server)
        .await;

    let api = GmailApiClient::with_base_url("test-token", &server.uri());
    super::api_methods::move_thread_to_inbox(&api, "t1")
        .await
        .unwrap();
}
