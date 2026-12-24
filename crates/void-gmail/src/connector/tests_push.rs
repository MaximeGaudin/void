//! GML-09: the opt-in IMAP IDLE push trigger, against a fake IMAP server on
//! 127.0.0.1 (plain TCP) and a wiremock Gmail API.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use void_core::connector::Connector;
use void_core::db::Database;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::push::{ImapEndpoint, PushSettings};
use super::GmailConnector;

const HISTORY: &str = "/gmail/v1/users/me/history";

enum Event {
    /// The decoded XOAUTH2 initial response of a login.
    Auth(String),
    /// Connection number `n` (from 1) reached IDLE.
    Idle(usize),
}

enum Action {
    Send(&'static str),
    Drop,
}

/// A scripted IMAP server: greeting, XOAUTH2, SELECT, IDLE; then writes
/// what the test sends, or drops the connection and accepts the next one.
struct FakeImap {
    port: u16,
    accepted: Arc<AtomicUsize>,
    events: mpsc::UnboundedReceiver<Event>,
    actions: mpsc::UnboundedSender<Action>,
}

impl FakeImap {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(AtomicUsize::new(0));
        let (event_tx, events) = mpsc::unbounded_channel();
        let (actions, mut action_rx) = mpsc::unbounded_channel::<Action>();
        let counter = accepted.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                write.write_all(b"* OK Gimap ready\r\n").await.unwrap();
                while let Ok(Some(line)) = lines.next_line().await {
                    let (tag, command) = line.split_once(' ').unwrap_or((&line, ""));
                    if let Some(b64) = command.strip_prefix("AUTHENTICATE XOAUTH2 ") {
                        let decoded = String::from_utf8(STANDARD.decode(b64).unwrap()).unwrap();
                        event_tx.send(Event::Auth(decoded)).ok();
                        write
                            .write_all(format!("{tag} OK Thats all she wrote!\r\n").as_bytes())
                            .await
                            .unwrap();
                    } else if command == "SELECT INBOX" {
                        let reply = format!(
                            "* FLAGS (\\Answered \\Flagged \\Draft \\Deleted \\Seen)\r\n\
                             * 3 EXISTS\r\n* 0 RECENT\r\n\
                             {tag} OK [READ-WRITE] INBOX selected. (Success)\r\n"
                        );
                        write.write_all(reply.as_bytes()).await.unwrap();
                    } else if command == "IDLE" {
                        write.write_all(b"+ idling\r\n").await.unwrap();
                        event_tx.send(Event::Idle(n)).ok();
                        match action_rx.recv().await {
                            Some(Action::Send(text)) => {
                                write.write_all(text.as_bytes()).await.unwrap();
                                // Keep the connection open until the next action.
                                match action_rx.recv().await {
                                    Some(Action::Drop) | None => break,
                                    Some(Action::Send(_)) => {}
                                }
                            }
                            Some(Action::Drop) | None => break,
                        }
                    }
                }
            }
        });
        Self {
            port,
            accepted,
            events,
            actions,
        }
    }

    async fn next_event(&mut self) -> Event {
        tokio::time::timeout(Duration::from_secs(10), self.events.recv())
            .await
            .expect("fake IMAP event in time")
            .expect("fake IMAP server running")
    }

    async fn wait_idle(&mut self, connection: usize) {
        loop {
            if let Event::Idle(n) = self.next_event().await {
                assert_eq!(n, connection);
                return;
            }
        }
    }
}

fn push_settings(imap_port: u16, api: &MockServer) -> PushSettings {
    let mut settings = PushSettings::imap_idle(Some(3600));
    settings.endpoint = ImapEndpoint {
        host: "127.0.0.1".into(),
        port: imap_port,
        tls: false,
    };
    settings.tokeninfo_url = format!("{}/tokeninfo", api.uri());
    settings.backoff_min = Duration::from_millis(50);
    settings.backoff_max = Duration::from_millis(200);
    settings
}

/// A Gmail API with an empty INBOX and a history that never changes, and a
/// `tokeninfo` answering with `scope`.
async fn gmail_api(scope: &str) -> MockServer {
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
        .and(path(HISTORY))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"historyId": "5"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/tokeninfo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "scope": scope, "expires_in": 3000})))
        .mount(&server)
        .await;
    server
}

const FULL_SCOPES: &str = "https://www.googleapis.com/auth/gmail.modify https://mail.google.com/";

async fn history_calls(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path() == HISTORY)
        .count()
}

async fn wait_for_history_calls(server: &MockServer, at_least: usize, within: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + within;
    while tokio::time::Instant::now() < deadline {
        if history_calls(server).await >= at_least {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

fn store() -> &'static std::path::Path {
    std::path::Path::new("/nonexistent-void-gmail-test-store")
}

/// Run `start_sync` in the background; returns the cancel token.
fn spawn_sync(connector: Arc<GmailConnector>) -> tokio_util::sync::CancellationToken {
    spawn_sync_in(connector, Arc::new(Database::open_in_memory().unwrap()))
}

fn spawn_sync_in(
    connector: Arc<GmailConnector>,
    db: Arc<Database>,
) -> tokio_util::sync::CancellationToken {
    let cancel = tokio_util::sync::CancellationToken::new();
    let stop = cancel.clone();
    tokio::spawn(async move { connector.start_sync(db, stop).await });
    cancel
}

#[tokio::test]
async fn exists_notification_triggers_a_history_sync_within_a_second() {
    let api = gmail_api(FULL_SCOPES).await;
    let mut imap = FakeImap::start().await;
    // A 1 s poll: while IDLE is connected it must not call the API.
    let connector = Arc::new(
        GmailConnector::new("gmail", None, store(), 1)
            .with_api_base_url(&api.uri())
            .with_push(Some(push_settings(imap.port, &api))),
    );
    let cancel = spawn_sync(connector.clone());

    match imap.next_event().await {
        Event::Auth(sasl) => {
            assert_eq!(
                sasl,
                "user=me@example.com\x01auth=Bearer test-token\x01\x01"
            )
        }
        Event::Idle(_) => panic!("IDLE before AUTHENTICATE"),
    }
    imap.wait_idle(1).await;
    assert!(wait_for_history_calls(&api, 1, Duration::from_secs(5)).await);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(connector.push_state.is_healthy());

    // Safety-net poll slowed down: no API sync for 2 s with a 1 s poll.
    let before = history_calls(&api).await;
    tokio::time::sleep(Duration::from_millis(2200)).await;
    assert_eq!(
        history_calls(&api).await,
        before,
        "poll ran while IDLE is healthy"
    );

    let sent = tokio::time::Instant::now();
    imap.actions.send(Action::Send("* 5 EXISTS\r\n")).unwrap();
    assert!(
        wait_for_history_calls(&api, before + 1, Duration::from_secs(1)).await,
        "no incremental sync within 1 s of * 5 EXISTS"
    );
    assert!(sent.elapsed() < Duration::from_secs(1));
    cancel.cancel();
}

#[tokio::test]
async fn dropped_connection_reconnects_and_runs_one_catch_up_sync() {
    let api = gmail_api(FULL_SCOPES).await;
    let mut imap = FakeImap::start().await;
    let connector = Arc::new(
        GmailConnector::new("gmail", None, store(), 3600)
            .with_api_base_url(&api.uri())
            .with_push(Some(push_settings(imap.port, &api))),
    );
    let cancel = spawn_sync(connector.clone());

    imap.wait_idle(1).await;
    assert!(wait_for_history_calls(&api, 1, Duration::from_secs(5)).await);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let before = history_calls(&api).await;

    imap.actions.send(Action::Drop).unwrap();
    imap.wait_idle(2).await;
    assert!(
        wait_for_history_calls(&api, before + 1, Duration::from_secs(2)).await,
        "no catch-up sync after the reconnect"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        history_calls(&api).await,
        before + 1,
        "exactly one catch-up"
    );
    assert_eq!(imap.accepted.load(Ordering::SeqCst), 2);
    assert!(connector.push_state.is_healthy());
    cancel.cancel();
}

/// Collects formatted log output.
#[derive(Clone, Default)]
struct LogBuf(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn token_without_mail_scope_skips_imap_and_says_to_rerun_setup() {
    let logs = LogBuf::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    // Current-thread runtime: the spawned sync runs on this thread.
    let _guard = tracing::subscriber::set_default(subscriber);

    let api = gmail_api("https://www.googleapis.com/auth/gmail.modify").await;
    let imap = FakeImap::start().await;
    let connector = Arc::new(
        GmailConnector::new("gmail", None, store(), 1)
            .with_api_base_url(&api.uri())
            .with_push(Some(push_settings(imap.port, &api))),
    );
    let cancel = spawn_sync(connector.clone());

    // Polling goes on at the normal period.
    assert!(wait_for_history_calls(&api, 2, Duration::from_secs(5)).await);
    assert!(connector
        .push_state
        .missing_scope
        .load(std::sync::atomic::Ordering::Relaxed));
    assert!(!connector.push_state.is_healthy());
    assert_eq!(
        imap.accepted.load(Ordering::SeqCst),
        0,
        "IMAP was attempted"
    );
    let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(text.contains("re-run `void setup`"), "{text}");
    assert!(text.contains("https://mail.google.com/"), "{text}");
    cancel.cancel();
}

#[test]
fn setup_asks_for_the_mail_scope_only_with_push() {
    let plain = GmailConnector::new("gmail", None, store(), 30);
    assert!(!plain.setup_scopes().contains(crate::auth::MAIL_SCOPE));
    let push = GmailConnector::new("gmail", None, store(), 30)
        .with_push(Some(PushSettings::imap_idle(None)));
    assert!(push.setup_scopes().contains(crate::auth::MAIL_SCOPE));
    assert!(push.setup_scopes().contains("gmail.modify"));
}

/// Polls the push status saved in `db` until it is `phase`.
async fn wait_for_phase(db: &Database, phase: super::PushPhase) -> super::PushStatus {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = super::load_push_status(db, "gmail") {
            if status.phase == phase {
                return status;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "push status never reached {phase:?}: {:?}",
            super::load_push_status(db, "gmail")
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// G1 follow-up: the push state is saved for `void doctor`, which runs in
// another process.
#[tokio::test]
async fn push_status_is_saved_for_doctor() {
    let api = gmail_api(FULL_SCOPES).await;
    let mut imap = FakeImap::start().await;
    let connector = Arc::new(
        GmailConnector::new("gmail", None, store(), 3600)
            .with_api_base_url(&api.uri())
            .with_push(Some(push_settings(imap.port, &api))),
    );
    let db = Arc::new(Database::open_in_memory().unwrap());
    let cancel = spawn_sync_in(connector, db.clone());
    imap.wait_idle(1).await;
    let connected = wait_for_phase(&db, super::PushPhase::Connected).await;
    assert!(connected.error.is_none());
    assert!(connected.since > 0);

    imap.actions.send(Action::Drop).unwrap();
    imap.wait_idle(2).await;
    wait_for_phase(&db, super::PushPhase::Connected).await;

    cancel.cancel();
    wait_for_phase(&db, super::PushPhase::Stopped).await;
}

#[tokio::test]
async fn missing_scope_is_saved_for_doctor() {
    // Same thread-local subscriber as the log test above: both reach the
    // same `warn!` callsite, and tracing caches a callsite's interest from
    // the first dispatcher that sees it.
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(LogBuf::default)
            .finish(),
    );
    let api = gmail_api("https://www.googleapis.com/auth/gmail.modify").await;
    let imap = FakeImap::start().await;
    let connector = Arc::new(
        GmailConnector::new("gmail", None, store(), 3600)
            .with_api_base_url(&api.uri())
            .with_push(Some(push_settings(imap.port, &api))),
    );
    let db = Arc::new(Database::open_in_memory().unwrap());
    let cancel = spawn_sync_in(connector, db.clone());
    wait_for_phase(&db, super::PushPhase::MissingScope).await;
    cancel.cancel();
}

/// The token is in the address `tokeninfo` is asked at, and the error is
/// saved for `void doctor` and the MCP `health` tool, which an agent reads.
#[tokio::test]
async fn a_failed_scope_check_does_not_save_the_token() {
    let api = gmail_api(FULL_SCOPES).await;
    let imap = FakeImap::start().await;
    let mut settings = push_settings(imap.port, &api);
    settings.tokeninfo_url = format!("{}/unavailable", api.uri());
    let connector = Arc::new(
        GmailConnector::new("gmail", None, store(), 3600)
            .with_api_base_url(&api.uri())
            .with_push(Some(settings)),
    );
    let db = Arc::new(Database::open_in_memory().unwrap());
    let cancel = spawn_sync_in(connector, db.clone());
    let error = wait_for_phase(&db, super::PushPhase::Disconnected)
        .await
        .error
        .unwrap();
    assert!(error.contains("404"), "{error}");
    assert!(!error.contains("access_token"), "{error}");
    cancel.cancel();
}
