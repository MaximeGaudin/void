//! Threads: replies counted on the first message, and read again from Slack.

use serde_json::{json, Value};
use wiremock::matchers::{method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};

use void_core::connector::{Connector, FetchedThread};
use void_core::db::Database;
use void_core::models::Message;

use super::sync::history_cursor_key;
use super::sync_tests::{channel_json, mount_users_and_channels, seed_message, test_connector};
use super::SlackConnector;

const ROOT: &str = "1741700000.000100";

fn row(db: &Database, ts: &str) -> Option<Message> {
    db.get_message_exact(&format!("test-slack-C1-{ts}"))
        .unwrap()
}

fn root_metadata(db: &Database, key: &str) -> Value {
    row(db, ROOT).unwrap().metadata.unwrap()[key].clone()
}

fn reply(ts: &str) -> Value {
    json!({"type": "message", "ts": ts, "user": "U1", "text": format!("reply {ts}"),
           "thread_ts": ROOT})
}

fn root(reply_count: u32, latest: &str) -> Value {
    json!({"type": "message", "ts": ROOT, "user": "U1", "text": "root", "thread_ts": ROOT,
           "reply_count": reply_count, "latest_reply": latest})
}

async fn mount_replies(server: &MockServer, pages: &[Vec<Value>]) {
    for (i, page) in pages.iter().enumerate() {
        let next = (i + 1 < pages.len()).then(|| format!("p{}", i + 1));
        let mock = Mock::given(method("GET"))
            .and(path("/conversations.replies"))
            .and(query_param("channel", "C1"))
            .and(query_param("ts", ROOT));
        let mock = match i {
            0 => mock.and(query_param_is_missing("cursor")),
            _ => mock.and(query_param("cursor", format!("p{i}"))),
        };
        mock.respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true, "messages": page, "has_more": next.is_some(),
            "response_metadata": {"next_cursor": next.unwrap_or_default()},
        })))
        .expect(1)
        .mount(server)
        .await;
    }
}

async fn mount_people(server: &MockServer) {
    Mock::given(path("/auth.test"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"ok": true, "user_id": "UME"})),
        )
        .mount(server)
        .await;
    Mock::given(path("/users.info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true, "user": {"id": "U1", "name": "ann", "real_name": "Ann"}})))
        .mount(server)
        .await;
}

async fn live(connector: &SlackConnector, db: &Database, ts: &str) -> FetchedThread {
    let message = row(db, ts).unwrap();
    connector.fetch_thread(db, &message).await.unwrap()
}

#[tokio::test]
async fn a_thread_read_again_is_completed_and_stays_out_of_the_inbox() {
    let server = MockServer::start().await;
    mount_people(&server).await;
    let known = "1741700300.000100";
    let mut app = reply("1741700250.000100");
    app["subtype"] = json!("bot_message");
    mount_replies(
        &server,
        &[
            vec![
                root(4, known),
                reply("1741700100.000100"),
                reply("1741700200.000100"),
            ],
            vec![root(4, known), app, reply(known)],
        ],
    )
    .await;

    let db = Database::open_in_memory().unwrap();
    let c = test_connector(&server.uri());
    seed_message(&db, "C1", "1741800000.000100");
    c.handle_socket_event(&event(reply(known)), &db).await;
    assert!(!row(&db, known).unwrap().is_archived);

    // Asked from a reply: the first message was never synced.
    let done = live(&c, &db, known).await;
    assert_eq!(
        done,
        FetchedThread {
            stored: 3,
            left_to_sync: 0
        }
    );
    for ts in [ROOT, "1741700100.000100", "1741700200.000100"] {
        let stored = row(&db, ts).unwrap();
        assert!(stored.is_archived, "{ts} is history");
        assert_eq!(stored.sender_name.as_deref(), Some("Ann"));
        assert_eq!(
            stored.context_id.as_deref(),
            Some("test-slack-thread-1741700000.000100")
        );
    }
    assert!(
        !row(&db, known).unwrap().is_archived,
        "what was in the inbox stays there"
    );
    assert_eq!(root_metadata(&db, "reply_count"), 4);
    assert_eq!(root_metadata(&db, "latest_reply"), known);
    // The app's message, which void does not store.
    assert_eq!(root_metadata(&db, "replies_not_stored"), 1);
}

fn event(message: Value) -> Value {
    let mut message = message;
    message["channel"] = json!("C1");
    json!({ "event": message })
}

/// A reply that the sync has not delivered yet must arrive through it: stored
/// here, it would never run its hooks nor show in the inbox.
#[tokio::test]
async fn replies_the_sync_has_yet_to_deliver_are_left_to_it() {
    let server = MockServer::start().await;
    mount_people(&server).await;
    let now = chrono::Utc::now().timestamp();
    let ts = |ago: i64| format!("{}.000100", now - ago);
    mount_replies(
        &server,
        &[vec![
            root(3, &ts(5)),
            reply("1741700100.000100"),
            reply(&ts(3_600)),
            reply(&ts(5)),
        ]],
    )
    .await;
    let db = Database::open_in_memory().unwrap();
    let c = test_connector(&server.uri());
    seed_message(&db, "C1", ROOT);
    // The last message received is two hours old.
    seed_message(&db, "C1", &ts(7_200));

    let done = live(&c, &db, ROOT).await;
    assert_eq!(
        done,
        FetchedThread {
            stored: 1,
            left_to_sync: 2
        }
    );
    assert!(row(&db, &ts(3_600)).is_none() && row(&db, &ts(5)).is_none());
    assert_eq!(root_metadata(&db, "reply_count"), 3);
}

/// Received messages can be newer than a gap that the catch-up is filling.
#[tokio::test]
async fn a_gap_of_a_recent_thread_is_left_to_the_catch_up() {
    let server = MockServer::start().await;
    mount_people(&server).await;
    let now = chrono::Utc::now().timestamp();
    let ts = |ago: i64| format!("{}.000100", now - ago);
    mount_replies(
        &server,
        &[vec![
            root(3, &ts(600)),
            reply(&ts(7_200)),
            reply(&ts(3_600)),
            reply(&ts(600)),
        ]],
    )
    .await;
    let db = Database::open_in_memory().unwrap();
    let c = test_connector(&server.uri());
    seed_message(&db, "C1", ROOT);
    c.handle_socket_event(&event(reply(&ts(600))), &db).await;
    db.set_sync_state("test-slack", &history_cursor_key("C1"), &ts(5_000))
        .unwrap();

    let done = live(&c, &db, ROOT).await;
    assert_eq!((done.stored, done.left_to_sync), (1, 1));
    assert!(row(&db, &ts(7_200)).unwrap().is_archived);
    assert!(row(&db, &ts(3_600)).is_none());
}

#[tokio::test]
async fn an_error_of_slack_stores_nothing() {
    let server = MockServer::start().await;
    mount_people(&server).await;
    Mock::given(path("/conversations.replies"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"ok": false, "error": "thread_not_found"})),
        )
        .mount(&server)
        .await;
    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", ROOT);
    let c = test_connector(&server.uri());
    let err = c
        .fetch_thread(&db, &row(&db, ROOT).unwrap())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("thread_not_found"), "{err}");
}

#[tokio::test]
async fn slack_rate_limits_are_waited_for() {
    let server = MockServer::start().await;
    mount_people(&server).await;
    Mock::given(path("/conversations.replies"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
        .up_to_n_times(1)
        .expect(1)
        .with_priority(1)
        .mount(&server)
        .await;
    mount_replies(
        &server,
        &[vec![
            root(1, "1741700100.000100"),
            reply("1741700100.000100"),
        ]],
    )
    .await;
    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", ROOT);
    seed_message(&db, "C1", "1741800000.000100");
    let c = test_connector(&server.uri());
    assert_eq!(live(&c, &db, ROOT).await.stored, 1);
}

#[tokio::test]
async fn a_live_reply_is_counted_once_on_the_first_message() {
    let server = MockServer::start().await;
    mount_people(&server).await;
    let db = Database::open_in_memory().unwrap();
    let c = test_connector(&server.uri());
    seed_message(&db, "C1", "1741800000.000100");
    // Slack never said how many replies there are: nothing is made up.
    let mut plain = root(0, "");
    for key in ["thread_ts", "reply_count", "latest_reply"] {
        plain.as_object_mut().unwrap().remove(key);
    }
    c.handle_socket_event(&event(plain), &db).await;
    c.handle_socket_event(&event(reply("1741700010.000100")), &db)
        .await;
    assert_eq!(root_metadata(&db, "reply_count"), Value::Null);

    // An event about the first message says it.
    let changed = |message: Value| {
        json!({"event": {"type": "message", "channel": "C1",
        "subtype": "message_changed", "message": message}})
    };
    c.handle_socket_event(&changed(root(5, "1741700020.000100")), &db)
        .await;
    assert_eq!(root_metadata(&db, "reply_count"), 5);
    // Already in the count.
    c.handle_socket_event(&event(reply("1741700020.000100")), &db)
        .await;
    assert_eq!(root_metadata(&db, "reply_count"), 5);
    for _ in 0..2 {
        c.handle_socket_event(&event(reply("1741700030.000100")), &db)
            .await;
    }
    assert_eq!(root_metadata(&db, "reply_count"), 6);
    assert_eq!(root_metadata(&db, "latest_reply"), "1741700030.000100");

    // An edit that does not mention the replies keeps the count.
    let edited = json!({"ts": ROOT, "user": "U1", "text": "edited"});
    c.handle_socket_event(&changed(edited), &db).await;
    assert_eq!(row(&db, ROOT).unwrap().body.as_deref(), Some("edited"));
    assert_eq!(root_metadata(&db, "reply_count"), 6);

    // A deleted reply leaves the count, once.
    let deleted = json!({"event": {"type": "message", "channel": "C1",
        "subtype": "message_deleted", "deleted_ts": "1741700030.000100"}});
    for _ in 0..2 {
        c.handle_socket_event(&deleted, &db).await;
    }
    assert_eq!(root_metadata(&db, "reply_count"), 5);
}

/// The catch-up reads again a thread whose first message is out of its window:
/// the count stored with that message follows.
#[tokio::test]
async fn the_catch_up_updates_the_count_of_an_old_thread() {
    let server = MockServer::start().await;
    mount_people(&server).await;
    mount_users_and_channels(&server, vec![channel_json("C1", "one")]).await;
    Mock::given(path("/conversations.history"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true, "messages": []})))
        .mount(&server)
        .await;
    let now = chrono::Utc::now().timestamp();
    let recent = format!("{}.000100", now - 86_400);
    let latest = format!("{}.000100", now - 3_600);
    mount_replies(
        &server,
        &[vec![root(8, &latest), reply(&recent), reply(&latest)]],
    )
    .await;
    let db = Database::open_in_memory().unwrap();
    let c = test_connector(&server.uri());
    seed_message(&db, "C1", ROOT);
    c.handle_socket_event(&event(reply(&recent)), &db).await;
    c.catch_up(&db).await.unwrap();
    assert!(!row(&db, &latest).unwrap().is_archived);
    assert_eq!(root_metadata(&db, "reply_count"), 8);
}
