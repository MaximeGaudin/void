//! Unit tests for WhatsApp RPC client/server integration.

use std::path::Path;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use void_core::models::MessageContent;

use crate::connector::WhatsAppConnector;
use crate::rpc::client::{react, reply_message, send_message};
use crate::rpc::Server;

// Only the Unix-socket end-to-end test exercises the raw protocol and stream IO;
// on Windows these would be unused imports (and `-D warnings` fails).
#[cfg(unix)]
use crate::rpc::protocol::{RpcContent, RpcMethod, RpcRequest, RpcResponseBody};
#[cfg(unix)]
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn start_test_server(
    dir: &Path,
    connection_id: &str,
) -> (CancellationToken, tokio::task::JoinHandle<()>) {
    let server = Server::new(dir);
    let connector = Arc::new(WhatsAppConnector::new(
        connection_id,
        dir.join(format!("whatsapp-{connection_id}.db"))
            .to_str()
            .unwrap(),
    ));
    server.register(connection_id, connector).await;
    let cancel = CancellationToken::new();
    let cancel_bg = cancel.clone();
    let listening = server.listening();
    let handle = tokio::spawn(async move {
        server.run(cancel_bg).await.unwrap();
    });
    listening.await;
    (cancel, handle)
}

#[tokio::test]
async fn client_send_returns_sync_not_ready_without_live_client() {
    let dir = std::env::temp_dir().join(format!("void-wa-rpc-client-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();

    let (cancel, server) = start_test_server(&dir, "whatsapp").await;

    let err = send_message(
        &dir,
        "whatsapp",
        "33612345678",
        MessageContent::from_text("hello"),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("not ready") || err.contains("not connected"),
        "{err}"
    );

    cancel.cancel();
    server.await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn client_reply_routes_to_registered_connection() {
    let dir = std::env::temp_dir().join(format!("void-wa-rpc-reply-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();

    let (cancel, server) = start_test_server(&dir, "whatsapp").await;

    let err = reply_message(
        &dir,
        "whatsapp",
        "120363@g.us:MSG123",
        MessageContent::from_text("reply"),
        true,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("not ready") || err.contains("not connected"),
        "{err}"
    );

    cancel.cancel();
    server.await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn client_unknown_connection_returns_error() {
    let dir = std::env::temp_dir().join(format!("void-wa-rpc-unknown-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();

    let (cancel, server) = start_test_server(&dir, "whatsapp").await;

    let err = send_message(&dir, "other-account", "336", MessageContent::from_text("x"))
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("other-account"), "{err}");

    cancel.cancel();
    server.await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn client_send_surfaces_connect_error_when_no_server() {
    // A store dir with no running server: the client must fail to connect
    // rather than hang or panic.
    let dir = std::env::temp_dir().join(format!("void-wa-rpc-noserver-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();

    let err = send_message(
        &dir,
        "whatsapp",
        "33612345678",
        MessageContent::from_text("hi"),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("failed to connect"), "{err}");

    std::fs::remove_dir_all(&dir).ok();
}

#[cfg(unix)]
#[tokio::test]
async fn end_to_end_protocol_on_unix_socket() {
    use crate::rpc::path::endpoint_path;

    let dir = std::env::temp_dir().join(format!("void-wa-rpc-e2e-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (cancel, server) = start_test_server(&dir, "wa").await;

    let req = RpcRequest {
        connection_id: "wa".into(),
        method: RpcMethod::Send {
            to: "336".into(),
            content: RpcContent::text("ping"),
        },
    };

    let mut stream = tokio::net::UnixStream::connect(endpoint_path(&dir))
        .await
        .unwrap();
    stream
        .write_all(req.encode_line().unwrap().as_bytes())
        .await
        .unwrap();
    stream.shutdown().await.ok();
    let mut buf = String::new();
    stream.read_to_string(&mut buf).await.unwrap();
    let resp = crate::rpc::protocol::RpcResponse::decode_line(&buf).unwrap();
    assert!(matches!(resp.body, RpcResponseBody::Error { .. }));

    cancel.cancel();
    server.await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

/// A daemon that accepts and never answers must not hang the CLI (WA-09).
#[cfg(unix)]
#[tokio::test]
async fn client_gives_up_on_a_daemon_that_never_answers() {
    let dir = std::env::temp_dir().join(format!("void-wa-rpc-silent-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let endpoint = crate::rpc::path::endpoint_path(&dir);
    crate::rpc::path::remove_stale_endpoint(&endpoint);
    let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
    let hold = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        drop(stream);
    });

    let request = RpcRequest {
        connection_id: "c".into(),
        method: RpcMethod::Send {
            to: "33612345678".into(),
            content: RpcContent::text("x"),
        },
    };
    let started = std::time::Instant::now();
    let err = crate::rpc::client::call_with_deadline(
        &dir,
        request,
        std::time::Duration::from_millis(200),
    )
    .await
    .unwrap_err();

    assert!(err.to_string().contains("did not answer"), "{err}");
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    hold.abort();
    crate::rpc::path::remove_stale_endpoint(&endpoint);
    std::fs::remove_dir_all(&dir).ok();
}

/// Concurrent clients are served independently.
#[cfg(unix)]
#[tokio::test]
async fn concurrent_clients_each_get_their_answer() {
    let dir = std::env::temp_dir().join(format!("void-wa-rpc-conc-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (cancel, handle) = start_test_server(&dir, "c").await;

    let calls = (0..8).map(|i| {
        let dir = dir.clone();
        tokio::spawn(async move {
            send_message(
                &dir,
                if i % 2 == 0 { "c" } else { "unknown" },
                "33612345678",
                MessageContent::from_text("x"),
            )
            .await
            .unwrap_err()
            .to_string()
        })
    });
    for (i, call) in calls.enumerate() {
        let err = call.await.unwrap();
        if i % 2 == 0 {
            assert!(err.contains("not ready"), "{err}");
        } else {
            assert!(err.contains("unknown"), "{err}");
        }
    }

    cancel.cancel();
    handle.await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

fn reaction() -> void_core::reactions::ReactionRequest {
    void_core::reactions::ReactionRequest {
        external_id: "MSG1".into(),
        conversation_external_id: "120363@g.us".into(),
        sender: "33611111111@s.whatsapp.net".into(),
        is_from_me: false,
        emoji: Some("👍".into()),
        remove: false,
    }
}

#[tokio::test]
async fn client_react_routes_to_the_live_whatsapp_connection() {
    let dir = std::env::temp_dir().join(format!("void-wa-rpc-react-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (cancel, server) = start_test_server(&dir, "whatsapp").await;

    let err = react(&dir, "whatsapp", reaction()).await.unwrap_err();
    assert!(err.to_string().contains("not ready"), "{err}");

    cancel.cancel();
    server.await.unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

/// An older daemon does not know `react` and hangs up.
#[cfg(unix)]
#[tokio::test]
async fn client_react_names_an_outdated_daemon() {
    let dir = std::env::temp_dir().join(format!("void-wa-rpc-old-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let endpoint = crate::rpc::path::endpoint_path(&dir);
    crate::rpc::path::remove_stale_endpoint(&endpoint);
    let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
    let old = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = String::new();
        stream.read_to_string(&mut request).await.unwrap();
        request
    });

    let err = react(&dir, "c", reaction()).await.unwrap_err();
    assert!(err.to_string().contains("void sync --restart"), "{err}");
    let request = RpcRequest::decode_line(&old.await.unwrap()).unwrap();
    assert_eq!(
        request.method,
        RpcMethod::React {
            request: reaction()
        }
    );
    crate::rpc::path::remove_stale_endpoint(&endpoint);
    std::fs::remove_dir_all(&dir).ok();
}

/// `void scheduled send`: the daemon claims the row, and a connection that is
/// not up leaves it waiting.
#[tokio::test]
async fn a_scheduled_message_is_sent_by_the_daemon() {
    use crate::rpc::client::{scheduling, send_scheduled};
    use void_core::db::{Database, HeldBy, NewScheduled, ScheduledStatus};
    use void_core::scheduled::{ScheduleOp, ScheduledContent};

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let db = Arc::new(Database::open(&dir.join("void.db")).unwrap());
    let now = chrono::Utc::now().timestamp();
    let new = NewScheduled {
        id: "sch_1".into(),
        connection_id: "wa".into(),
        connector: "whatsapp".into(),
        conversation_id: None,
        target: "33612345678@s.whatsapp.net".into(),
        reply_to: None,
        in_thread: false,
        reply_address: None,
        names: vec!["33612345678".into()],
        content: ScheduledContent::text_only("hello"),
        held_by: HeldBy::Void,
        service_id: None,
        unless_reply: false,
        send_at: now + 3600,
    };
    db.insert_scheduled(&new, now).unwrap();

    let server = Server::new(dir).with_scheduled(Arc::clone(&db), 3600);
    let session = dir.join("whatsapp-wa.db");
    let connector = Arc::new(WhatsAppConnector::new("wa", session.to_str().unwrap()));
    server.register("wa", connector).await;
    let cancel = CancellationToken::new();
    let (stop, listening) = (cancel.clone(), server.listening());
    let running = tokio::spawn(async move { server.run(stop).await.unwrap() });
    listening.await;

    assert!(send_scheduled(dir, "wa", "sch_1").await.unwrap().is_none());
    let row = db.get_scheduled("sch_1").unwrap().unwrap();
    assert_eq!(row.status, ScheduledStatus::Waiting, "{:?}", row.error);
    assert!(row.error.is_some(), "why it did not leave");
    // The connection of another message.
    let other = send_scheduled(dir, "other", "sch_1").await;
    assert!(other.is_err());

    let op = ScheduleOp::List { known: Vec::new() };
    let refused = scheduling(dir, "wa", op).await.unwrap_err().to_string();
    assert!(refused.contains("does not hold"), "{refused}");

    cancel.cancel();
    running.await.unwrap();
}

/// It hangs up on a send with mentions too: nothing goes out without them.
#[cfg(unix)]
#[tokio::test]
async fn an_outdated_daemon_refuses_mentions_and_members() {
    let dir = std::env::temp_dir().join(format!("void-wa-rpc-old-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let endpoint = crate::rpc::path::endpoint_path(&dir);
    crate::rpc::path::remove_stale_endpoint(&endpoint);
    let listener = tokio::net::UnixListener::bind(&endpoint).unwrap();
    let old = tokio::spawn(async move {
        let mut requests = Vec::new();
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = String::new();
            stream.read_to_string(&mut request).await.unwrap();
            requests.push(request);
        }
        requests
    });

    let target = void_core::mentions::MentionTarget::Reply {
        message_id: "1@g.us:M1".into(),
        in_thread: true,
    };
    let sent = crate::rpc::send_mentioning(
        &dir,
        "c",
        target.clone(),
        RpcContent::text("hi @{7@lid}"),
        vec!["7@lid".into()],
    );
    let err = sent.await.unwrap_err().to_string();
    assert!(err.contains("void sync --restart"), "{err}");
    let err = crate::rpc::members(&dir, "c", "1@g.us").await.unwrap_err();
    assert!(err.to_string().contains("void sync --restart"), "{err}");

    let requests = old.await.unwrap();
    // An older version reads the method first, and does not know this one.
    assert!(requests[0].contains(r#""method":"send_mentioning""#));
    assert_eq!(
        RpcRequest::decode_line(&requests[0]).unwrap().method,
        RpcMethod::SendMentioning {
            target,
            content: RpcContent::text("hi @{7@lid}"),
            mentions: vec!["7@lid".into()],
        }
    );
    crate::rpc::path::remove_stale_endpoint(&endpoint);
    std::fs::remove_dir_all(&dir).ok();
}
