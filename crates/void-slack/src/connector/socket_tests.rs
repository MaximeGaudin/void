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
