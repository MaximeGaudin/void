//! Tests for history sync: per-conversation cursors, pagination, failures.

use wiremock::matchers::{method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};

use void_core::db::Database;
use void_core::models::Message;

use super::sync::history_cursor_key;
use super::SlackConnector;

pub(crate) fn test_connector(server_uri: &str) -> SlackConnector {
    SlackConnector::new(
        "test-slack",
        "test-token",
        "xapp-test",
        None,
        None,
        &std::env::temp_dir(),
        None,
    )
    .unwrap()
    .with_api_base_url(server_uri)
}

pub(crate) fn channel_json(id: &str, name: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "name": name,
        "is_channel": true,
        "is_group": false,
        "is_im": false,
        "is_mpim": false,
        "is_private": false
    })
}

pub(crate) async fn mount_users_and_channels(
    server: &MockServer,
    channels: Vec<serde_json::Value>,
) {
    Mock::given(method("GET"))
        .and(path("/users.list"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": true, "members": []})),
        )
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/conversations.list"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": true, "channels": channels})),
        )
        .mount(server)
        .await;
}

fn history(messages: Vec<(&str, &str)>) -> serde_json::Value {
    let msgs: Vec<serde_json::Value> = messages
        .into_iter()
        .map(|(ts, text)| serde_json::json!({"ts": ts, "user": "U1", "text": text}))
        .collect();
    serde_json::json!({"ok": true, "messages": msgs})
}

/// Seed one stored message so `catch_up` has a watermark. The conversation
/// is stored as sync stores it (with its Slack flags).
pub(crate) fn seed_message(db: &Database, channel: &str, ts: &str) {
    let flags: crate::api::SlackConversation =
        serde_json::from_value(channel_json(channel, channel)).unwrap();
    db.upsert_conversation(&super::map_conversation(
        &flags,
        "test-slack",
        &Default::default(),
    ))
    .unwrap();
    db.upsert_message(&Message {
        id: format!("test-slack-{channel}-{ts}"),
        conversation_id: format!("test-slack-{channel}"),
        connection_id: "test-slack".into(),
        connector: "slack".into(),
        external_id: format!("{channel}:{ts}"),
        sender: "U1".into(),
        sender_name: None,
        sender_avatar_url: None,
        body: Some("seed".into()),
        timestamp: super::parse_ts(ts).unwrap(),
        synced_at: None,
        is_archived: false,
        is_saved: false,
        reply_to_id: None,
        media_type: None,
        metadata: None,
        context_id: None,
        context: None,
        is_from_me: None,
        is_read: None,
        mentions: None,
    })
    .unwrap();
}

/// SLK-01: a conversation that fails during catch-up keeps its own cursor,
/// so the next catch-up asks for its gap again instead of starting after the
/// newest message of another conversation.
#[tokio::test]
async fn failed_conversation_keeps_its_gap_for_next_catch_up() {
    let server = MockServer::start().await;
    mount_users_and_channels(
        &server,
        vec![channel_json("C1", "one"), channel_json("C2", "two")],
    )
    .await;

    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", "1741700000.000100");
    db.set_sync_state("test-slack", &history_cursor_key("C1"), "1741700000.000100")
        .unwrap();
    db.set_sync_state("test-slack", &history_cursor_key("C2"), "1741700000.000100")
        .unwrap();

    // Run 1: C1 fails (non-retryable error), C2 returns a newer message.
    let c1_fail = Mock::given(method("GET"))
        .and(path("/conversations.history"))
        .and(query_param("channel", "C1"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": false, "error": "not_in_channel"})),
        )
        .mount_as_scoped(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/conversations.history"))
        .and(query_param("channel", "C2"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(history(vec![("1741709999.000100", "c2")])),
        )
        .mount(&server)
        .await;

    let connector = test_connector(&server.uri());
    let failed = connector.catch_up(&db).await.unwrap();
    assert_eq!(failed, 1);
    assert_eq!(
        db.get_sync_state("test-slack", &history_cursor_key("C1"))
            .unwrap()
            .as_deref(),
        Some("1741700000.000100"),
        "the failed conversation's cursor must not move"
    );
    assert_eq!(
        db.get_sync_state("test-slack", &history_cursor_key("C2"))
            .unwrap()
            .as_deref(),
        Some("1741709999.000100")
    );
    drop(c1_fail);

    // Run 2: C1 is healthy again and is asked from its own cursor (less the
    // overlap of two days).
    Mock::given(method("GET"))
        .and(path("/conversations.history"))
        .and(query_param("channel", "C1"))
        .and(query_param("oldest", "1741527200"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(history(vec![("1741705000.000100", "gap")])),
        )
        .expect(1)
        .mount(&server)
        .await;

    let failed = connector.catch_up(&db).await.unwrap();
    assert_eq!(failed, 0);
    let gap = db.get_message("test-slack-C1-1741705000.000100").unwrap();
    assert_eq!(gap.unwrap().body.as_deref(), Some("gap"));
}

/// SLK-01: history is paginated to the end; there is no 10-page cap that
/// silently drops the oldest part of a large gap.
#[tokio::test]
async fn history_pagination_has_no_page_cap() {
    let server = MockServer::start().await;
    mount_users_and_channels(&server, vec![channel_json("C1", "one")]).await;

    const PAGES: usize = 12;
    for page in 0..PAGES {
        let ts = format!("17417{:05}.000100", page);
        let mut body = history(vec![(ts.as_str(), "m")]);
        if page + 1 < PAGES {
            body["has_more"] = serde_json::json!(true);
            body["response_metadata"] =
                serde_json::json!({"next_cursor": format!("p{}", page + 1)});
        }
        let mock = Mock::given(method("GET"))
            .and(path("/conversations.history"))
            .and(query_param("channel", "C1"));
        let mock = if page == 0 {
            mock.and(query_param_is_missing("cursor"))
        } else {
            mock.and(query_param("cursor", format!("p{page}")))
        };
        mock.respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .mount(&server)
            .await;
    }

    let db = Database::open_in_memory().unwrap();
    let failed = test_connector(&server.uri()).backfill(&db).await.unwrap();
    assert_eq!(failed, 0);
    for page in 0..PAGES {
        let id = format!("test-slack-C1-17417{:05}.000100", page);
        assert!(
            db.get_message(&id).unwrap().is_some(),
            "page {page} missing"
        );
    }
}

/// SLK-01: a backfill with a failed conversation is reported as incomplete,
/// so `backfill_done` is not recorded.
#[tokio::test]
async fn backfill_with_failed_conversation_is_not_done() {
    let server = MockServer::start().await;
    mount_users_and_channels(&server, vec![channel_json("C1", "one")]).await;
    Mock::given(method("GET"))
        .and(path("/conversations.history"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": false, "error": "not_in_channel"})),
        )
        .mount(&server)
        .await;

    let db = Database::open_in_memory().unwrap();
    let failed = test_connector(&server.uri()).backfill(&db).await.unwrap();
    assert_eq!(failed, 1);
    assert!(db
        .get_sync_state("test-slack", &history_cursor_key("C1"))
        .unwrap()
        .is_none());
}

/// SLK-02: a reply posted while void was offline, in a thread whose parent
/// is older than the catch-up window, is fetched through
/// `conversations.replies` even though `conversations.history` returns
/// nothing for the window.
#[tokio::test]
async fn catch_up_refreshes_locally_known_threads() {
    let server = MockServer::start().await;
    mount_users_and_channels(&server, vec![channel_json("C1", "one")]).await;

    let now = chrono::Utc::now().timestamp();
    let parent_ts = format!("{}.000100", now - 3 * 86_400);
    let cursor_ts = format!("{}.000100", now - 3_600);
    // Less the overlap of two days.
    let oldest = (now - 3_600 - 2 * 86_400).to_string();
    let reply_ts = format!("{}.000100", now - 600);

    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", &parent_ts);
    // Mark the seeded message as a thread parent, as the mapping does.
    let mut parent = db
        .get_message(&format!("test-slack-C1-{parent_ts}"))
        .unwrap()
        .unwrap();
    parent.context_id = Some(format!("test-slack-thread-{parent_ts}"));
    db.upsert_message(&parent).unwrap();
    db.set_sync_state("test-slack", &history_cursor_key("C1"), &cursor_ts)
        .unwrap();

    Mock::given(method("GET"))
        .and(path("/conversations.history"))
        .respond_with(ResponseTemplate::new(200).set_body_json(history(vec![])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/conversations.replies"))
        .and(query_param("ts", parent_ts.as_str()))
        .and(query_param("oldest", oldest.as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "messages": [
                {"ts": parent_ts, "thread_ts": parent_ts, "user": "U1", "text": "parent", "reply_count": 1},
                {"ts": reply_ts, "thread_ts": parent_ts, "user": "U1", "text": "late reply"}
            ]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let failed = test_connector(&server.uri()).catch_up(&db).await.unwrap();
    assert_eq!(failed, 0);
    let reply = db
        .get_message(&format!("test-slack-C1-{reply_ts}"))
        .unwrap()
        .expect("late thread reply stored");
    assert_eq!(reply.body.as_deref(), Some("late reply"));
}

/// SLK-03: when the manifest export fails after `tooling.tokens.rotate`
/// succeeded, the new refresh token is kept in memory and saved to
/// `config.toml` (the old one is already consumed by Slack).
#[tokio::test]
async fn rotated_config_token_is_saved_even_if_manifest_export_fails() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/tooling.tokens.rotate"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "token": "xoxe.xoxp-new-access",
            "refresh_token": "xoxe-new-refresh"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/apps.manifest.export"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.toml");
    std::fs::write(
        &config_path,
        r#"
[[connections]]
id = "test-slack"
type = "slack"
app_token = "xapp-test"
user_token = "xoxp-test"
app_id = "A0123456"
config_refresh_token = "xoxe-old-refresh"
"#,
    )
    .unwrap();

    let mut connector = SlackConnector::new(
        "test-slack",
        "xoxp-test",
        "xapp-test",
        Some("A0123456"),
        Some("xoxe-old-refresh"),
        dir.path(),
        Some(&config_path),
    )
    .unwrap();
    connector.manifest_base_url = server.uri();

    assert!(connector.run_event_subscription_check().await.is_err());

    assert_eq!(
        connector.config_refresh_token.lock().unwrap().as_deref(),
        Some("xoxe-new-refresh")
    );
    let saved = std::fs::read_to_string(&config_path).unwrap();
    assert!(
        saved.contains("xoxe-new-refresh"),
        "config.toml must hold the rotated token: {saved}"
    );
    assert!(connector.config_token_error().is_none());
}

/// SLK-03: a refresh token Slack rejects is remembered, so `health_check`
/// can report it instead of only checking that a token is present.
#[tokio::test]
async fn rejected_config_token_is_reported() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/tooling.tokens.rotate"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": false, "error": "invalid_refresh_token"})),
        )
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let mut connector = SlackConnector::new(
        "test-slack",
        "xoxp-test",
        "xapp-test",
        Some("A0123456"),
        Some("xoxe-old-refresh"),
        dir.path(),
        Some(&dir.path().join("missing.toml")),
    )
    .unwrap();
    connector.manifest_base_url = server.uri();

    assert!(connector.run_event_subscription_check().await.is_err());
    let err = connector.config_token_error().expect("error recorded");
    assert!(err.contains("invalid_refresh_token"), "{err}");
}

/// SLK-04: `updated` (a settings-change timestamp) no longer decides which
/// conversations are read; a channel whose settings have not changed in
/// years still gets its new messages.
#[tokio::test]
async fn stale_updated_field_does_not_skip_conversation() {
    let server = MockServer::start().await;
    let mut chan = channel_json("C1", "one");
    chan["updated"] = serde_json::json!(1_500_000_000_000u64);
    let mut chan_secs = channel_json("C2", "two");
    chan_secs["updated"] = serde_json::json!(1_500_000_000u64);
    mount_users_and_channels(&server, vec![chan, chan_secs]).await;
    Mock::given(method("GET"))
        .and(path("/conversations.history"))
        .and(query_param("channel", "C2"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(history(vec![("1741705000.000100", "new")])),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/conversations.history"))
        .and(query_param("channel", "C1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(history(vec![])))
        .expect(1)
        .mount(&server)
        .await;

    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", "1741700000.000100");
    test_connector(&server.uri()).catch_up(&db).await.unwrap();
    assert!(db
        .get_message("test-slack-C2-1741705000.000100")
        .unwrap()
        .is_some());
}

/// SLK-06: a public channel the user is not a member of is not read.
#[tokio::test]
async fn non_member_channels_are_not_read() {
    let server = MockServer::start().await;
    let mut joined = channel_json("C1", "joined");
    joined["is_member"] = serde_json::json!(true);
    let mut other = channel_json("C2", "not-joined");
    other["is_member"] = serde_json::json!(false);
    let dm = serde_json::json!({"id": "D1", "is_im": true, "user": "U1"});
    mount_users_and_channels(&server, vec![joined, other, dm]).await;
    for (channel, calls) in [("C1", 1), ("C2", 0), ("D1", 1)] {
        Mock::given(method("GET"))
            .and(path("/conversations.history"))
            .and(query_param("channel", channel))
            .respond_with(ResponseTemplate::new(200).set_body_json(history(vec![])))
            .expect(calls)
            .named(channel)
            .mount(&server)
            .await;
    }
    let db = Database::open_in_memory().unwrap();
    test_connector(&server.uri()).backfill(&db).await.unwrap();
    assert!(db.get_conversation("test-slack-C2").unwrap().is_none());
}

/// CH-9: the first reply to a message, its edit and its deletion are read
/// although the cursor is past the message. What void does not have before the
/// cursor stays out.
#[tokio::test]
async fn catch_up_reads_again_what_is_just_before_the_cursor() {
    let server = MockServer::start().await;
    mount_users_and_channels(&server, vec![channel_json("C1", "one")]).await;
    let now = chrono::Utc::now().timestamp();
    let ts = |ago: i64| format!("{}.000100", now - ago);
    let (parent, quiet, gone, unknown) = (ts(9_000), ts(8_000), ts(7_000), ts(6_000));
    let (cursor, reply) = (ts(5_000), ts(600));
    // Received live: the cursor is still before it.
    let gone_live = ts(4_000);

    let db = Database::open_in_memory().unwrap();
    for stored in [&parent, &quiet, &gone, &cursor, &gone_live] {
        seed_message(&db, "C1", stored);
    }
    let key = history_cursor_key("C1");
    db.set_sync_state("test-slack", &key, &cursor).unwrap();
    db.set_sync_state("test-slack", "backfill_done", "1")
        .unwrap();

    Mock::given(path("/conversations.history"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "messages": [
                {"ts": gone_live, "user": "USLACKBOT", "subtype": "tombstone", "text": "deleted"},
                {"ts": cursor, "user": "U1", "text": "last"},
                {"ts": unknown, "user": "U1", "text": "unknown"},
                {"ts": gone, "user": "USLACKBOT", "subtype": "tombstone", "text": "deleted"},
                {"ts": quiet, "thread_ts": quiet, "reply_count": 1, "latest_reply": ts(7_900),
                 "user": "U1", "text": "edited"},
                {"ts": parent, "thread_ts": parent, "reply_count": 1, "latest_reply": reply,
                 "user": "U1", "text": "seed"}]})))
        .mount(&server)
        .await;
    Mock::given(path("/conversations.replies"))
        .and(query_param("ts", parent.as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "messages": [
                {"ts": reply, "thread_ts": parent, "user": "U2", "text": "first reply"}]})))
        .expect(1)
        .mount(&server)
        .await;

    // Any request for the thread of `quiet` would fail the pass.
    let failed = test_connector(&server.uri()).catch_up(&db).await.unwrap();
    assert_eq!(failed, 0);
    let body = |ts: &str| {
        let id = format!("test-slack-C1-{ts}");
        db.get_message(&id).unwrap().and_then(|m| m.body)
    };
    assert_eq!(body(&reply).as_deref(), Some("first reply"));
    assert_eq!(body(&quiet).as_deref(), Some("edited"));
    assert_eq!(body(&gone), None);
    assert_eq!(body(&gone_live), None);
    assert_eq!(body(&unknown), None);
    let after = db.get_sync_state("test-slack", &key).unwrap();
    assert_eq!(
        after.as_deref(),
        Some(gone_live.as_str()),
        "never moves back"
    );
}

/// CH-9: a busy conversation is not read again over the whole two days.
#[tokio::test]
async fn the_overlap_is_bounded() {
    let server = MockServer::start().await;
    mount_users_and_channels(&server, vec![channel_json("C1", "one")]).await;
    let mut page = history(vec![
        ("1741700000.000100", "seed"),
        ("1741699980.000100", "a"),
    ]);
    page["has_more"] = serde_json::json!(true);
    page["response_metadata"] = serde_json::json!({"next_cursor": "more"});
    Mock::given(path("/conversations.history"))
        .respond_with(ResponseTemplate::new(200).set_body_json(page))
        .expect(2)
        .mount(&server)
        .await;
    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", "1741700000.000100");
    db.set_sync_state("test-slack", &history_cursor_key("C1"), "1741700000.000100")
        .unwrap();
    test_connector(&server.uri()).catch_up(&db).await.unwrap();
}

/// R2-CH-1: with `oldest` alone Slack goes forward from it, so in a busy
/// conversation the pages of the overlap came first and the pass stopped
/// before the new messages.
#[tokio::test]
async fn new_messages_are_read_before_a_long_overlap() {
    let server = MockServer::start().await;
    mount_users_and_channels(&server, vec![channel_json("C1", "one")]).await;
    let page = |messages, more: bool| {
        let mut page = history(messages);
        page["has_more"] = serde_json::json!(more);
        page["response_metadata"] = serde_json::json!({"next_cursor": "more"});
        ResponseTemplate::new(200).set_body_json(page)
    };
    let old = || vec![("1741700000.000100", "seed"), ("1741699980.000100", "a")];
    let new = vec![("1741700020.000100", "d"), ("1741700010.000100", "new")];
    Mock::given(path("/conversations.history"))
        .and(query_param_is_missing("latest"))
        .respond_with(page(old(), true))
        .mount(&server)
        .await;
    Mock::given(path("/conversations.history"))
        .and(query_param_is_missing("cursor"))
        .respond_with(page(new, true))
        .mount(&server)
        .await;
    Mock::given(path("/conversations.history"))
        .respond_with(page(old(), true))
        .mount(&server)
        .await;
    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", "1741700000.000100");
    let key = history_cursor_key("C1");
    db.set_sync_state("test-slack", &key, "1741700000.000100")
        .unwrap();
    test_connector(&server.uri()).catch_up(&db).await.unwrap();
    let stored = db.get_message("test-slack-C1-1741700010.000100").unwrap();
    assert_eq!(stored.unwrap().body.as_deref(), Some("new"));
    let cursor = db.get_sync_state("test-slack", &key).unwrap();
    assert_eq!(cursor.as_deref(), Some("1741700020.000100"));
}

/// R2-CH-2: a conversation that always fails keeps the first import from being
/// complete, so it starts over at each start of the daemon. Messages missed in
/// the other conversations are still news.
#[tokio::test]
async fn an_incomplete_import_does_not_silence_new_messages() {
    let server = MockServer::start().await;
    let channels = ["C1", "C2", "C3"].map(|id| channel_json(id, id));
    mount_users_and_channels(&server, channels.to_vec()).await;
    let now = chrono::Utc::now().timestamp();
    let (cursor, missed) = (format!("{}.000100", now - 900), format!("{now}.000100"));
    for channel in ["C1", "C2"] {
        Mock::given(path("/conversations.history"))
            .and(query_param("channel", channel))
            .respond_with(ResponseTemplate::new(200).set_body_json(history(vec![(&missed, "m")])))
            .mount(&server)
            .await;
    }
    Mock::given(path("/conversations.history"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": false, "error": "not_in_channel"})),
        )
        .mount(&server)
        .await;

    let db = Database::open_in_memory().unwrap();
    // C1 was imported by an earlier start, C2 was not.
    db.set_sync_state("test-slack", &history_cursor_key("C1"), &cursor)
        .unwrap();
    let (runner, runs) = void_core::test_fixtures::hooks::counting_hook_runner();
    db.set_hook_runner(runner);
    assert_eq!(
        test_connector(&server.uri()).backfill(&db).await.unwrap(),
        1
    );
    assert_eq!(
        runs.settled_runs().await,
        vec![format!("test-slack-C1-{missed}")]
    );
}

/// R2-CH-4: the cursor of a quiet channel is older than the retention period;
/// the old replies of its active thread do not come back after they were
/// deleted for their age.
#[tokio::test]
async fn replies_past_retention_do_not_come_back() {
    let server = MockServer::start().await;
    mount_users_and_channels(&server, vec![channel_json("C1", "one")]).await;
    let now = chrono::Utc::now().timestamp();
    let ts = |days: i64| format!("{}.000100", now - days * 86_400);
    let (parent, expired, recent, missed) = (ts(40), ts(20), ts(3), ts(1));
    let reply = |ts: &str| serde_json::json!({"ts": ts, "thread_ts": parent, "user": "U1", "text": "reply"});

    Mock::given(path("/conversations.history"))
        .respond_with(ResponseTemplate::new(200).set_body_json(history(vec![])))
        .mount(&server)
        .await;
    Mock::given(path("/conversations.replies"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "messages": [reply(&parent), reply(&expired), reply(&recent), reply(&missed)]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", &recent);
    let id = |ts: &str| format!("test-slack-C1-{ts}");
    let mut stored = db.get_message(&id(&recent)).unwrap().unwrap();
    stored.context_id = Some(format!("test-slack-thread-{parent}"));
    db.upsert_message(&stored).unwrap();
    db.set_sync_state("test-slack", &history_cursor_key("C1"), &parent)
        .unwrap();

    let connector = test_connector(&server.uri()).with_history_days(15);
    assert_eq!(connector.catch_up(&db).await.unwrap(), 0);
    assert!(db.get_message(&id(&missed)).unwrap().is_some());
    assert!(db.get_message(&id(&expired)).unwrap().is_none());
}

/// R3-CH-1: a message without replies that is deleted while void is stopped
/// leaves nothing in the history. One that Slack only left out stays.
#[tokio::test]
async fn a_message_deleted_offline_without_a_trace_is_deleted() {
    let server = MockServer::start().await;
    mount_users_and_channels(&server, vec![channel_json("C1", "one")]).await;
    let now = chrono::Utc::now().timestamp();
    let ts = |ago: i64| format!("{}.000100", now - ago);
    let (kept, gone, left_out, cursor) = (ts(9_000), ts(8_000), ts(7_000), ts(5_000));
    let db = Database::open_in_memory().unwrap();
    for stored in [&kept, &gone, &left_out, &cursor] {
        seed_message(&db, "C1", stored);
    }
    db.set_sync_state("test-slack", &history_cursor_key("C1"), &cursor)
        .unwrap();

    Mock::given(path("/conversations.history"))
        .and(query_param("limit", "200"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(history(vec![(&cursor, "seed"), (&kept, "seed")])),
        )
        .mount(&server)
        .await;
    for (looked_up, found) in [(&gone, vec![]), (&left_out, vec![(&*left_out, "seed")])] {
        Mock::given(path("/conversations.history"))
            .and(query_param("oldest", looked_up.as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(history(found)))
            .expect(1)
            .mount(&server)
            .await;
    }
    Mock::given(path("/conversations.replies"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": false, "error": "thread_not_found"})),
        )
        .mount(&server)
        .await;

    assert_eq!(
        test_connector(&server.uri()).catch_up(&db).await.unwrap(),
        0
    );
    for (ts, deleted) in [(&kept, false), (&gone, true), (&left_out, false)] {
        let stored = db.get_message(&format!("test-slack-C1-{ts}")).unwrap();
        assert_eq!(stored.unwrap().is_deleted(), deleted, "{ts}");
    }
}

/// R3-CH-2: an edit arrives between the reading of a new message and its
/// storing, which waits for the threads of the conversation.
#[tokio::test]
async fn an_edit_during_the_catch_up_is_kept() {
    let server = MockServer::start().await;
    mount_users_and_channels(&server, vec![channel_json("C1", "one")]).await;
    let ts = "1741700005.000100";
    Mock::given(path("/conversations.history"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "messages": [{"ts": ts, "thread_ts": ts, "reply_count": 1,
                "latest_reply": "1741700006.000100", "user": "U1", "text": "before"}]
        })))
        .mount(&server)
        .await;
    Mock::given(path("/conversations.replies"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(history(vec![]))
                .set_delay(std::time::Duration::from_millis(500)),
        )
        .mount(&server)
        .await;
    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", "1741700000.000100");
    let connector = test_connector(&server.uri());
    let edit = serde_json::json!({"event": {"type": "message", "subtype": "message_changed",
        "channel": "C1", "message": {"type": "message", "ts": ts, "user": "U1",
            "text": "after", "edited": {"user": "U1", "ts": "1741700007.000000"}}}});
    let live = async {
        let asked = |r: &wiremock::Request| r.url.path() == "/conversations.replies";
        while !server.received_requests().await.unwrap().iter().any(asked) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        connector.handle_socket_event(&edit, &db).await;
    };
    let (failed, ()) = tokio::join!(connector.catch_up(&db), live);
    assert_eq!(failed.unwrap(), 0);
    let stored = db.get_message(&format!("test-slack-C1-{ts}")).unwrap();
    assert_eq!(stored.unwrap().body.as_deref(), Some("after"));
}

/// R3-CH-3: a conversation could not be read by the first import. Once it can,
/// what was sent since that import is news, and what was sent before is not.
#[tokio::test]
async fn a_late_import_runs_hooks_for_what_is_new() {
    let server = MockServer::start().await;
    mount_users_and_channels(&server, vec![channel_json("C1", "one")]).await;
    let refused = Mock::given(path("/conversations.history"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": false, "error": "not_in_channel"})),
        )
        .mount_as_scoped(&server)
        .await;
    let start = 1_741_700_000;
    let clock = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(start));
    let mut connector = test_connector(&server.uri());
    connector.simulated_now = Some(clock.clone());
    let db = Database::open_in_memory().unwrap();
    let (runner, runs) = void_core::test_fixtures::hooks::counting_hook_runner();
    db.set_hook_runner(runner);
    assert_eq!(connector.backfill(&db).await.unwrap(), 1);
    drop(refused);

    let (old, new) = (
        format!("{}.000100", start - 60),
        format!("{}.000100", start + 60),
    );
    Mock::given(path("/conversations.history"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(history(vec![(&new, "new"), (&old, "old")])),
        )
        .mount(&server)
        .await;
    clock.store(start + 600, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(connector.backfill(&db).await.unwrap(), 0);
    assert_eq!(
        runs.settled_runs().await,
        vec![format!("test-slack-C1-{new}")]
    );
}

/// R3-CH-5: void cannot reach Slack any more in the middle of a conversation:
/// it does not try each of its threads in turn.
#[tokio::test]
async fn threads_are_not_tried_one_by_one_without_an_answer() {
    let server = MockServer::start().await;
    mount_users_and_channels(&server, vec![channel_json("C1", "one")]).await;
    let parent = |ts: &str| {
        serde_json::json!({"ts": ts, "thread_ts": ts, "reply_count": 1,
                           "latest_reply": "1741709999.000100", "user": "U1", "text": "parent"})
    };
    Mock::given(path("/conversations.history"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "messages": [parent("1741700003.000100"), parent("1741700002.000100")]
        })))
        .mount(&server)
        .await;
    // One request and its five retries.
    Mock::given(path("/conversations.replies"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
        .expect(6)
        .mount(&server)
        .await;
    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", "1741700000.000100");
    assert_eq!(
        test_connector(&server.uri()).catch_up(&db).await.unwrap(),
        1
    );
}
