//! Socket Mode tests against a local WebSocket server.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use void_core::db::Database;

use super::sync_tests::{channel_json, mount_users_and_channels, seed_message, test_connector};

/// A Socket Mode server: every accepted connection is reported on the
/// channel with its index and gets the frames `script(index)` returns. The
/// connection then stays open until the client goes away.
pub(crate) struct WsServer {
    pub url: String,
    pub accepted: mpsc::UnboundedReceiver<usize>,
    #[allow(dead_code)] // read by the ack tests
    pub received: Arc<tokio::sync::Mutex<Vec<String>>>,
}

pub(crate) async fn start_ws_server(
    script: impl Fn(usize) -> Vec<String> + Send + Sync + 'static,
) -> WsServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::unbounded_channel();
    let received = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let received_srv = received.clone();
    let count = Arc::new(AtomicUsize::new(0));
    let script = Arc::new(script);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let index = count.fetch_add(1, Ordering::SeqCst);
            let tx = tx.clone();
            let script = script.clone();
            let received = received_srv.clone();
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                let _ = tx.send(index);
                for frame in script(index) {
                    if ws.send(WsMessage::Text(frame.into())).await.is_err() {
                        return;
                    }
                }
                while let Some(Ok(msg)) = ws.next().await {
                    if let WsMessage::Text(t) = msg {
                        received.lock().await.push(t.to_string());
                    }
                }
            });
        }
    });
    WsServer {
        url,
        accepted: rx,
        received,
    }
}

pub(crate) async fn mount_connections_open(server: &MockServer, ws_url: &str) {
    Mock::given(method("POST"))
        .and(path("/apps.connections.open"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": true, "url": ws_url})),
        )
        .mount(server)
        .await;
}

/// SLK-04: after a disconnect the socket is reopened before the catch-up
/// re-poll finishes; the re-poll runs concurrently.
#[tokio::test]
async fn reconnects_before_catch_up_completes() {
    let server = MockServer::start().await;
    mount_users_and_channels(&server, vec![channel_json("C1", "one")]).await;
    // A catch-up that takes far longer than the test allows.
    Mock::given(method("GET"))
        .and(path("/conversations.history"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": true, "messages": []}))
                .set_delay(Duration::from_secs(30)),
        )
        .mount(&server)
        .await;

    let mut ws = start_ws_server(|index| {
        if index == 0 {
            vec![r#"{"type":"disconnect","reason":"refresh_requested"}"#.to_string()]
        } else {
            vec![r#"{"type":"hello"}"#.to_string()]
        }
    })
    .await;
    mount_connections_open(&server, &ws.url).await;

    let db = Arc::new(Database::open_in_memory().unwrap());
    seed_message(&db, "C1", "1741700000.000100");
    let connector = Arc::new(test_connector(&server.uri()));
    let cancel = tokio_util::sync::CancellationToken::new();

    let task = {
        let connector = connector.clone();
        let db = db.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move { connector.run_socket_mode(&db, &cancel).await })
    };

    assert_eq!(ws.accepted.recv().await, Some(0));
    let second = tokio::time::timeout(Duration::from_secs(10), ws.accepted.recv())
        .await
        .expect("socket must reconnect while the catch-up is still running");
    assert_eq!(second, Some(1));

    // The catch-up did start (it is the slow history call) and is still
    // pending while the new socket is up.
    let mut history_calls = 0;
    for _ in 0..50 {
        history_calls = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == "/conversations.history")
            .count();
        if history_calls > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(history_calls >= 1, "catch-up should run concurrently");

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("cancellation must stop both the socket and the catch-up")
        .unwrap()
        .unwrap();
}

/// SLK-09: a rejected app token ends Socket Mode with an error instead of
/// retrying every 5 seconds forever.
#[tokio::test]
async fn rejected_app_token_is_fatal() {
    let server = MockServer::start().await;
    mount_users_and_channels(&server, vec![]).await;
    Mock::given(method("POST"))
        .and(path("/apps.connections.open"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": false, "error": "invalid_auth"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let db = Database::open_in_memory().unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        test_connector(&server.uri()).run_socket_mode(&db, &cancel),
    )
    .await
    .expect("must not loop");
    let err = result.unwrap_err().to_string();
    assert!(err.contains("void setup"), "{err}");
}

/// SLK-09: a WebSocket handshake that never completes times out and the
/// connection is retried, instead of blocking Socket Mode forever.
#[tokio::test]
async fn stalled_websocket_handshake_times_out_and_retries() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_url = format!("ws://{}/", listener.local_addr().unwrap());
    let (tx, mut accepted) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream); // accept, never answer the upgrade
            let _ = tx.send(());
        }
    });

    let server = MockServer::start().await;
    mount_users_and_channels(&server, vec![]).await;
    mount_connections_open(&server, &ws_url).await;
    let mut connector = test_connector(&server.uri());
    connector.socket_timing = super::socket_mode::SocketTiming {
        connect_timeout: Duration::from_millis(200),
        backoff_base: Duration::from_millis(50),
        backoff_max: Duration::from_millis(100),
        ..Default::default()
    };
    let db = Database::open_in_memory().unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    let run = connector.run_socket_mode(&db, &cancel);
    let check = async {
        for _ in 0..2 {
            tokio::time::timeout(Duration::from_secs(3), accepted.recv())
                .await
                .expect("a new connection attempt after the timeout")
                .unwrap();
        }
        cancel.cancel();
    };
    let (result, ()) = tokio::join!(run, check);
    result.unwrap();
}

/// SLK-09: cancellation is observed during a long `Retry-After` wait.
#[tokio::test]
async fn cancellation_interrupts_rate_limit_wait() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users.list"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "100000"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/search.messages"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "100000"))
        .mount(&server)
        .await;
    let db = Arc::new(Database::open_in_memory().unwrap());
    let connector = test_connector(&server.uri());
    let cancel = tokio_util::sync::CancellationToken::new();
    let stopper = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        cancel.cancel();
    };
    use void_core::connector::Connector;
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(connector.start_sync(db, cancel.clone()), stopper)
    })
    .await
    .expect("shutdown must not wait for Retry-After");
    result.unwrap();
}

/// SLK-10: a hung manifest call does not keep Socket Mode from starting.
#[tokio::test]
async fn hung_manifest_call_does_not_block_socket_start() {
    let server = MockServer::start().await;
    mount_users_and_channels(&server, vec![]).await;
    Mock::given(method("POST"))
        .and(path("/tooling.tokens.rotate"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": false, "error": "slow"}))
                .set_delay(Duration::from_secs(120)),
        )
        .mount(&server)
        .await;
    let mut ws = start_ws_server(|_| vec![r#"{"type":"hello"}"#.to_string()]).await;
    mount_connections_open(&server, &ws.url).await;

    let dir = tempfile::tempdir().unwrap();
    let mut connector = super::SlackConnector::new(
        "test-slack",
        "xoxp-test",
        "xapp-test",
        Some("A0123456"),
        Some("xoxe-refresh"),
        dir.path(),
        Some(&dir.path().join("config.toml")),
    )
    .unwrap()
    .with_api_base_url(&server.uri());
    connector.manifest_base_url = server.uri();

    let db = Arc::new(Database::open_in_memory().unwrap());
    db.set_sync_state("test-slack", "backfill_done", "1")
        .unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    use void_core::connector::Connector;
    let check = async {
        tokio::time::timeout(Duration::from_secs(5), ws.accepted.recv())
            .await
            .expect("socket must connect while the manifest call hangs");
        cancel.cancel();
    };
    let (result, ()) = tokio::join!(connector.start_sync(db, cancel.clone()), check);
    result.unwrap();
}

/// History calls answered so far.
async fn calls(server: &MockServer, url_path: &str) -> usize {
    let requests = server.received_requests().await.unwrap();
    requests.iter().filter(|r| r.url.path() == url_path).count()
}

fn quick() -> super::socket_mode::SocketTiming {
    super::socket_mode::SocketTiming {
        backoff_base: Duration::from_millis(50),
        backoff_max: Duration::from_millis(50),
        history_gap: Duration::from_millis(300),
        history_retry: Duration::from_millis(300),
        ..Default::default()
    }
}

/// CH-2: what was sent while the connection was down is read once it is back,
/// although the first attempt, during the outage, failed.
#[tokio::test]
async fn history_is_read_again_after_a_failed_catch_up() {
    let server = MockServer::start().await;
    // The network is down for the first pass.
    Mock::given(path("/conversations.list"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"ok": false, "error": "team_access_not_granted"}),
            ),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    mount_users_and_channels(&server, vec![channel_json("C1", "one")]).await;
    let missed = serde_json::json!({"ts": "1741700005.000100", "user": "U1", "text": "missed"});
    Mock::given(path("/conversations.history"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": true, "messages": [missed]})),
        )
        .mount(&server)
        .await;
    let ws = start_ws_server(|_| vec![r#"{"type":"hello"}"#.to_string()]).await;
    mount_connections_open(&server, &ws.url).await;

    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", "1741700000.000100");
    db.set_sync_state("test-slack", "backfill_done", "1")
        .unwrap();
    let mut connector = test_connector(&server.uri());
    connector.socket_timing = quick();
    let cancel = tokio_util::sync::CancellationToken::new();
    let check = async {
        let stored = || db.get_message("test-slack-C1-1741700005.000100").unwrap();
        for _ in 0..100 {
            if stored().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        cancel.cancel();
        assert!(stored().is_some(), "the missed message must be stored");
    };
    let (result, ()) = tokio::join!(connector.run_socket_mode(&db, &cancel), check);
    result.unwrap();
}

/// CH-2: a socket that keeps dropping does not re-poll the workspace at each
/// connection.
#[tokio::test]
async fn a_flapping_socket_does_not_repeat_the_catch_up() {
    let server = MockServer::start().await;
    mount_users_and_channels(&server, vec![]).await;
    let mut ws = start_ws_server(|_| {
        vec![
            r#"{"type":"hello"}"#.to_string(),
            r#"{"type":"disconnect","reason":"refresh_requested"}"#.to_string(),
        ]
    })
    .await;
    mount_connections_open(&server, &ws.url).await;
    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", "1741700000.000100");
    let mut connector = test_connector(&server.uri());
    connector.socket_timing = super::socket_mode::SocketTiming {
        history_gap: Duration::from_secs(60),
        ..quick()
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    let check = async {
        while ws.accepted.recv().await != Some(3) {}
        cancel.cancel();
    };
    let (result, ()) = tokio::join!(connector.run_socket_mode(&db, &cancel), check);
    result.unwrap();
    assert_eq!(calls(&server, "/conversations.list").await, 1);
}

/// CH-10: `auth.test` failed at start; the user's own messages are still
/// recognised once the socket is up.
#[tokio::test]
async fn own_messages_are_flagged_although_the_start_was_offline() {
    let server = MockServer::start().await;
    Mock::given(path("/auth.test"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": false, "error": "org_login_required"})),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(path("/auth.test"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": true, "user_id": "UME"})),
        )
        .mount(&server)
        .await;
    mount_users_and_channels(&server, vec![channel_json("C1", "one")]).await;
    let event = serde_json::json!({"type": "events_api", "envelope_id": "e1", "payload": {
        "event": {"type": "message", "channel": "C1", "ts": "1741700005.000100",
                  "user": "UME", "text": "mine"}}});
    let ws = start_ws_server(move |_| vec![event.to_string()]).await;
    mount_connections_open(&server, &ws.url).await;
    let db = Arc::new(Database::open_in_memory().unwrap());
    seed_message(&db, "C1", "1741700000.000100");
    let connector = test_connector(&server.uri());
    let cancel = tokio_util::sync::CancellationToken::new();
    use void_core::connector::Connector;
    let check = async {
        let stored = || db.get_message("test-slack-C1-1741700005.000100").unwrap();
        for _ in 0..100 {
            if stored().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        cancel.cancel();
        assert_eq!(stored().unwrap().metadata.unwrap()["is_from_me"], true);
    };
    let (result, ()) = tokio::join!(connector.start_sync(db.clone(), cancel.clone()), check);
    result.unwrap();
}

/// CH-16: a live message moves its conversation up, an older one does not
/// move it back.
#[tokio::test]
async fn live_messages_date_their_conversation() {
    let connector = test_connector("http://127.0.0.1:9");
    connector.users.insert(
        "U1",
        super::mapping::CachedUser {
            name: "Bob".into(),
            avatar_url: None,
            handle: None,
        },
    );
    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", "1741700000.000100");
    for ts in ["1741700050.000100", "1741700020.000100"] {
        let event = serde_json::json!({"event": {"type": "message", "channel": "C1",
            "ts": ts, "user": "U1", "text": "x"}});
        connector.handle_socket_event(&event, &db).await;
    }
    let conv = db.get_conversation("test-slack-C1").unwrap().unwrap();
    assert_eq!(conv.last_message_at, Some(1_741_700_050));
}

/// CH-8: the edit of a message void does not have is not a new message.
#[tokio::test]
async fn an_edit_of_an_unknown_message_is_ignored() {
    let connector = test_connector("http://127.0.0.1:9");
    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", "1741700000.000100");
    let edit = serde_json::json!({"event": {"type": "message", "subtype": "message_changed",
        "channel": "C1", "message": {"type": "message", "ts": "1600000000.000100",
                                     "user": "", "text": "edited"}}});
    connector.handle_socket_event(&edit, &db).await;
    let all = db.list_messages("test-slack-C1", 10, None, None).unwrap();
    assert_eq!(all.len(), 1);
}

/// CH-17: a deleted message with replies leaves a tombstone.
#[tokio::test]
async fn a_tombstone_deletes_the_message() {
    let connector = test_connector("http://127.0.0.1:9");
    let db = Database::open_in_memory().unwrap();
    seed_message(&db, "C1", "1741700000.000100");
    let deleted = serde_json::json!({"event": {"type": "message", "subtype": "message_changed",
        "channel": "C1", "message": {"type": "message", "subtype": "tombstone",
            "ts": "1741700000.000100", "user": "USLACKBOT", "text": "This message was deleted."}}});
    connector.handle_socket_event(&deleted, &db).await;
    let stored = db.get_message("test-slack-C1-1741700000.000100").unwrap();
    assert!(stored.unwrap().is_deleted());
}

/// R3-CH-5: a conversation that cannot be read is tried again by itself: a pass
/// over the whole workspace each time is hundreds of requests.
#[tokio::test]
async fn only_what_was_not_read_is_tried_again() {
    let server = MockServer::start().await;
    let channels = ["C1", "C2"].map(|id| channel_json(id, id));
    mount_users_and_channels(&server, channels.to_vec()).await;
    let answer = |channel: &'static str, body: serde_json::Value| {
        Mock::given(path("/conversations.history"))
            .and(wiremock::matchers::query_param("channel", channel))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
    };
    answer("C1", serde_json::json!({"ok": true, "messages": []}))
        .expect(1)
        .mount(&server)
        .await;
    let refused = serde_json::json!({"ok": false, "error": "not_in_channel"});
    answer("C2", refused).expect(4).mount(&server).await;
    let ws = start_ws_server(|_| vec![r#"{"type":"hello"}"#.to_string()]).await;
    mount_connections_open(&server, &ws.url).await;
    let db = Database::open_in_memory().unwrap();
    let mut connector = test_connector(&server.uri());
    connector.socket_timing = super::socket_mode::SocketTiming {
        history_retry: Duration::from_millis(20),
        history_retry_max: Duration::from_millis(20),
        ..quick()
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    let check = async {
        // Four passes, each with its saved items.
        for _ in 0..200 {
            if calls(&server, "/search.messages").await == 4 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        cancel.cancel();
    };
    let (result, ()) = tokio::join!(connector.run_socket_mode(&db, &cancel), check);
    result.unwrap();
}

/// R3-CH-6: a socket that is accepted and dropped at once is not reopened twice
/// a second for ever.
#[tokio::test]
async fn a_socket_dropped_at_once_is_reopened_more_and_more_slowly() {
    let server = MockServer::start().await;
    mount_users_and_channels(&server, vec![]).await;
    let mut ws = start_ws_server(|_| {
        vec![r#"{"type":"disconnect","reason":"too_many_websockets"}"#.to_string()]
    })
    .await;
    mount_connections_open(&server, &ws.url).await;
    let db = Database::open_in_memory().unwrap();
    let mut connector = test_connector(&server.uri());
    connector.socket_timing.backoff_base = Duration::from_secs(60);
    let cancel = tokio_util::sync::CancellationToken::new();
    let check = async {
        assert_eq!(ws.accepted.recv().await, Some(0));
        assert_eq!(ws.accepted.recv().await, Some(1), "the first time at once");
        let third = tokio::time::timeout(Duration::from_secs(2), ws.accepted.recv()).await;
        cancel.cancel();
        assert!(third.is_err(), "reopened again without a pause");
    };
    let (result, ()) = tokio::join!(connector.run_socket_mode(&db, &cancel), check);
    result.unwrap();
}

/// R4-CH-8: the socket was replaced before a pass over what was left to read:
/// the other conversations have to be read again.
#[tokio::test]
async fn a_partial_pass_belongs_to_the_connection_of_the_full_one() {
    let server = MockServer::start().await;
    mount_users_and_channels(&server, vec![channel_json("C1", "one")]).await;
    let connector = test_connector(&server.uri());
    let db = Database::open_in_memory().unwrap();
    connector.caught_up.connected();
    let first = connector.pass_session();
    assert_eq!(first, connector.caught_up.session());
    // No history is mounted: C1 cannot be read.
    assert_eq!(connector.history_pass(&db, false).await.unwrap(), 1);

    connector.caught_up.disconnected(&db, "test-slack");
    connector.caught_up.connected();
    connector.scope_next_pass(true);
    assert_eq!(connector.pass_session(), first);
    connector.scope_next_pass(false);
    assert_eq!(connector.pass_session(), connector.caught_up.session());
}

/// R4-CH-9: a conversation that fails for some minutes is read in the end,
/// without a new connection of the socket.
#[tokio::test]
async fn what_failed_several_times_is_still_read_later() {
    let server = MockServer::start().await;
    mount_users_and_channels(&server, vec![channel_json("C1", "one")]).await;
    let history = |body: serde_json::Value| {
        Mock::given(path("/conversations.history"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
    };
    history(serde_json::json!({"ok": false, "error": "missing_scope"}))
        .up_to_n_times(6)
        .mount(&server)
        .await;
    history(serde_json::json!({"ok": true, "messages": []}))
        .mount(&server)
        .await;
    let ws = start_ws_server(|_| vec![r#"{"type":"hello"}"#.to_string()]).await;
    mount_connections_open(&server, &ws.url).await;
    let db = Database::open_in_memory().unwrap();
    let mut connector = test_connector(&server.uri());
    connector.socket_timing = super::socket_mode::SocketTiming {
        history_retry: Duration::from_millis(20),
        history_retry_max: Duration::from_millis(20),
        history_slow_retry: Duration::from_millis(50),
        ..quick()
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    let check = async {
        let known = || {
            let at = db.get_sync_state("test-slack", "caught_up_at").unwrap();
            at.is_some_and(|at| !at.is_empty())
        };
        for _ in 0..200 {
            if known() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let known = known();
        cancel.cancel();
        assert!(known, "never read again");
    };
    let (result, ()) = tokio::join!(connector.run_socket_mode(&db, &cancel), check);
    result.unwrap();
}

/// R5-5: the sync ended while a few conversations were left to read. Once it
/// starts again, the others may have missed messages too.
#[tokio::test]
async fn a_sync_that_starts_again_reads_every_conversation() {
    let server = MockServer::start().await;
    let channels = ["C1", "C2"].map(|id| channel_json(id, id));
    mount_users_and_channels(&server, channels.to_vec()).await;
    for (channel, body) in [
        (
            "C1",
            serde_json::json!({"ok": false, "error": "not_in_channel"}),
        ),
        ("C2", serde_json::json!({"ok": true, "messages": []})),
    ] {
        Mock::given(path("/conversations.history"))
            .and(wiremock::matchers::query_param("channel", channel))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
    }
    let ws = start_ws_server(|_| vec![r#"{"type":"hello"}"#.to_string()]).await;
    mount_connections_open(&server, &ws.url).await;
    let db = Database::open_in_memory().unwrap();
    let mut connector = test_connector(&server.uri());
    connector.socket_timing = quick();
    // What the pass of the sync that ended was to read.
    assert_eq!(connector.history_pass(&db, false).await.unwrap(), 1);
    connector.scope_next_pass(true);

    let cancel = tokio_util::sync::CancellationToken::new();
    let check = async {
        let read = || {
            let at = db.get_sync_state("test-slack", "caught_up_at").unwrap();
            at.is_some_and(|at| !at.is_empty())
        };
        for _ in 0..100 {
            if read() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let read = read();
        cancel.cancel();
        assert!(read, "C2 was not read again");
    };
    let (result, ()) = tokio::join!(connector.run_socket_mode(&db, &cancel), check);
    result.unwrap();
}

/// R4-CH-10: a conversation the user cannot see any more does not hold back the
/// messages of the others. Any other failure does.
#[tokio::test]
async fn only_a_refused_conversation_may_stay_unread() {
    for (error, alone) in [("not_in_channel", true), ("missing_scope", false)] {
        let server = MockServer::start().await;
        let channels = ["C1", "C2"].map(|id| channel_json(id, id));
        mount_users_and_channels(&server, channels.to_vec()).await;
        for (channel, body) in [
            ("C1", serde_json::json!({"ok": false, "error": error})),
            ("C2", serde_json::json!({"ok": true, "messages": []})),
        ] {
            Mock::given(path("/conversations.history"))
                .and(wiremock::matchers::query_param("channel", channel))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .mount(&server)
                .await;
        }
        let ws = start_ws_server(|_| vec![r#"{"type":"hello"}"#.to_string()]).await;
        mount_connections_open(&server, &ws.url).await;
        let db = Database::open_in_memory().unwrap();
        let mut connector = test_connector(&server.uri());
        connector.socket_timing = quick();
        let cancel = tokio_util::sync::CancellationToken::new();
        let check = async {
            while calls(&server, "/search.messages").await < 2 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let at = db.get_sync_state("test-slack", "caught_up_at").unwrap();
            cancel.cancel();
            assert_eq!(at.is_some_and(|at| !at.is_empty()), alone, "{error}");
        };
        let (result, ()) = tokio::join!(connector.run_socket_mode(&db, &cancel), check);
        result.unwrap();
    }
}
