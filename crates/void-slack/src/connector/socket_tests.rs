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
