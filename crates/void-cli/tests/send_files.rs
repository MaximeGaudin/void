//! `void send` and `void reply` with files, end to end: through a sync daemon
//! played by this test (the real endpoint, stub connectors that reach no
//! service) and directly, against a mock server.
#![cfg(unix)]

mod common;

use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::SeededStore;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use void_core::connector::Connector;
use void_core::models::{ConnectorType, HealthStatus, MessageContent};
use void_core::test_fixtures::{make_conversation, make_message};

const SERVICES: [&str; 6] = [
    "slack", "gmail", "whatsapp", "telegram", "linkedin", "imessage",
];

/// A message as a connector got it: text, then name, type and content of
/// each file.
type Sent = (String, Vec<(String, Option<String>, Vec<u8>)>);

struct Stub {
    kind: &'static str,
    sent: Arc<Mutex<Vec<Sent>>>,
}

#[async_trait::async_trait]
impl Connector for Stub {
    fn connector_type(&self) -> ConnectorType {
        ConnectorType::from_static(self.kind)
    }
    fn connection_id(&self) -> &str {
        self.kind
    }
    async fn start_sync(
        &self,
        _db: Arc<void_core::db::Database>,
        _cancel: CancellationToken,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn health_check(&self) -> anyhow::Result<HealthStatus> {
        anyhow::bail!("unused")
    }
    async fn send_message(&self, _to: &str, content: MessageContent) -> anyhow::Result<String> {
        let files = content.files().into_iter().map(|f| {
            let name = f.path.file_name().unwrap().to_string_lossy().into_owned();
            Ok((name, f.mime_type, std::fs::read(&f.path)?))
        });
        let files = files.collect::<anyhow::Result<Vec<_>>>()?;
        if content.text() == "slow" {
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
        anyhow::ensure!(
            !files.iter().any(|f| f.0 == "bad.png"),
            "refused by the service"
        );
        let mut sent = self.sent.lock().unwrap();
        sent.push((content.text().to_string(), files));
        Ok(format!("sent-{}", sent.len()))
    }
    async fn reply(&self, _: &str, content: MessageContent, _: bool) -> anyhow::Result<String> {
        self.send_message("", content).await
    }
}

struct Daemon {
    sb: SeededStore,
    sent: Arc<Mutex<Vec<Sent>>>,
    cancel: CancellationToken,
    server: tokio::task::JoinHandle<()>,
    _lock: void_core::sync::FileLock,
}

fn seed(sb: &SeededStore, kind: &str) {
    let conversation = format!("{kind}-dm");
    let mut c = make_conversation(&conversation, kind, &conversation);
    c.connector = kind.into();
    sb.db().upsert_conversation(&c).unwrap();
    let id = format!("{kind}-m");
    let mut m = make_message(&id, &conversation, kind, "hello", 1_700_000_000);
    m.connector = kind.into();
    sb.db().upsert_message(&m).unwrap();
}

impl Daemon {
    async fn start() -> Self {
        let sb = SeededStore::new();
        let store = sb.dir().join("store");
        let sent = Arc::default();
        let server = void_whatsapp::rpc::Server::new(&store);
        for kind in SERVICES {
            sb.append_config(&format!(
                "[[connections]]\nid = \"{kind}\"\ntype = \"{kind}\"\n"
            ));
            let sent = Arc::clone(&sent);
            server
                .register_connector(kind, Arc::new(Stub { kind, sent }))
                .await;
            seed(&sb, kind);
        }
        let cancel = CancellationToken::new();
        let listening = server.listening();
        let stop = cancel.clone();
        let server = tokio::spawn(async move { server.run(stop).await.unwrap() });
        listening.await;
        let lock = store.join(void_core::sync::LOCK_FILE);
        Self {
            sb,
            sent,
            cancel,
            server,
            _lock: void_core::sync::FileLock::acquire(&lock).unwrap(),
        }
    }

    async fn stop(self) {
        self.cancel.cancel();
        self.server.await.unwrap();
    }

    fn take(&self) -> Vec<Sent> {
        std::mem::take(&mut self.sent.lock().unwrap())
    }
}

fn spawn(sb: &SeededStore, args: &[&str]) -> Child {
    let cmd = sb.cmd();
    let mut std_cmd = std::process::Command::new(cmd.get_program());
    std_cmd.args(cmd.get_args());
    for (key, value) in cmd.get_envs() {
        match value {
            Some(value) => std_cmd.env(key, value),
            None => std_cmd.env_remove(key),
        };
    }
    std_cmd
        .env_remove("VOID_MCP")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

/// Run void with `input` on its stdin.
fn void(sb: &SeededStore, args: &[&str], input: &[u8]) -> Output {
    let mut child = spawn(sb, args);
    // It may refuse before it reads: a broken pipe is fine.
    let _ = child.stdin.take().unwrap().write_all(input);
    child.wait_with_output().unwrap()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn json_of(out: &Output) -> Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", stderr(out)))
}

/// A reply to message `id`. A new mail with Gmail: void sends its replies
/// itself, not through the daemon.
fn target<'a>(kind: &str, id: &'a str) -> Vec<&'a str> {
    match kind {
        "gmail" => vec!["send", "--via", "gmail", "--to", "bob@x.com"],
        _ => vec!["reply", id],
    }
}

/// Copies of stdin in the store.
fn copies(sb: &SeededStore) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(sb.dir().join("store/outgoing")) else {
        return Vec::new();
    };
    let dirs = entries.map(|e| e.unwrap().path()).filter(|p| p.is_dir());
    dirs.flat_map(|d| std::fs::read_dir(d).unwrap())
        .map(|e| e.unwrap().path())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn stdin_reaches_every_service_and_leaves_nothing() {
    let d = Daemon::start().await;
    // Not text, and over the 1 MiB of a request to the daemon.
    let photo: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    for kind in SERVICES {
        let id = format!("{kind}-m");
        let to = target(kind, &id);
        let file = ["--message", "look", "--file", "-"];
        let named = ["--file-name", "photo de été.jpg"];
        let out = void(&d.sb, &[&to[..], &file, &named].concat(), &photo);
        assert!(out.status.success(), "{kind}: {}", stderr(&out));
        let file = ("photo de été.jpg".to_string(), None, photo.clone());
        assert!(d.take() == [("look".to_string(), vec![file])], "{kind}");
        assert_eq!(json_of(&out)["data"]["id"], "sent-1");
        assert_eq!(copies(&d.sb), Vec::<PathBuf>::new(), "{kind}");
    }

    let send = "send --via whatsapp --to 336 --message x --file - --file-name a --file-type a/b";
    let out = void(&d.sb, &send.split(' ').collect::<Vec<_>>(), b"hi");
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(d.take()[0].1[0].1.as_deref(), Some("a/b"));

    // Failures: refused by the service, nothing on stdin, a folder in the name.
    for (name, input, why) in [
        ("bad.png", "x", "refused by the service"),
        ("a.png", "", "stdin is empty"),
        ("../a.png", "x", "invalid --file-name"),
    ] {
        let args = ["reply", "slack-m", "--message", "m", "--file", "-"];
        let args = [&args[..], &["--file-name", name]].concat();
        let out = void(&d.sb, &args, input.as_bytes());
        assert!(!out.status.success());
        assert!(stderr(&out).contains(why), "{}", stderr(&out));
        assert_eq!(copies(&d.sb), Vec::<PathBuf>::new(), "{name}");
    }
    assert!(d.take().is_empty());
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn several_files_take_as_many_messages_as_the_service_needs() {
    let d = Daemon::start().await;
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, name).unwrap();
        path.to_str().unwrap().to_string()
    };
    let (a, bad) = (path("a.png"), path("bad.png"));
    let send = |kind: &str, last: &str| {
        let id = format!("{kind}-m");
        let to = target(kind, &id);
        let args = ["--message", "text", "--file", &a];
        let stdin = ["--file", "-", "--file-name", "b.png", "--file", last];
        void(&d.sb, &[&to[..], &args, &stdin].concat(), b"B")
    };
    let shape = |sent: Vec<Sent>| -> Vec<(String, usize)> {
        sent.into_iter().map(|(t, f)| (t, f.len())).collect()
    };
    for kind in SERVICES {
        let out = send(kind, &a);
        assert!(out.status.success(), "{kind}: {}", stderr(&out));
        let ids = json_of(&out)["data"]["ids"].clone();
        let sent = shape(d.take());
        if matches!(kind, "slack" | "gmail") {
            assert_eq!(sent, [("text".into(), 3)], "{kind}");
            assert_eq!(ids, json!(["sent-1"]));
        } else {
            let expected = [("text".into(), 1), (String::new(), 1), (String::new(), 1)];
            assert_eq!(sent, expected, "{kind}");
            assert_eq!(ids, json!(["sent-1", "sent-2", "sent-3"]));
        }
    }

    let out = send("telegram", &bad);
    assert_eq!(out.status.code(), Some(1));
    let envelope = json_of(&out);
    assert_eq!(envelope["data"]["status"], "partial");
    assert_eq!(envelope["data"]["ids"], json!(["sent-1", "sent-2"]));
    assert_eq!(
        envelope["data"]["messages"][2],
        json!({
            "files": ["bad.png"], "id": null, "status": "failed",
            "error": "refused by the service",
        })
    );
    assert!(envelope["error"].as_str().unwrap().contains("2 of 3"));
    assert_eq!(d.take().len(), 2);
    assert_eq!(copies(&d.sb), Vec::<PathBuf>::new());
    d.stop().await;
}

/// Start a send that blocks: before the end of stdin, or in the service.
fn start_slow(d: &Daemon, close_stdin: bool) -> Child {
    let args = ["reply", "slack-m", "--message", "slow", "--file", "-"];
    let mut child = spawn(&d.sb, &[&args[..], &["--file-name", "a.txt"]].concat());
    child.stdin.as_mut().unwrap().write_all(b"part").unwrap();
    if close_stdin {
        drop(child.stdin.take());
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    while copies(&d.sb).is_empty() {
        assert!(Instant::now() < deadline, "no copy of stdin");
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(300));
    child
}

fn signal(child: &Child, signal: i32) {
    // SAFETY: a signal to the child of this test, which was not waited for.
    assert_eq!(unsafe { libc::kill(child.id() as i32, signal) }, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_send_leaves_nothing() {
    let d = Daemon::start().await;
    for (close_stdin, sig) in [
        (false, libc::SIGINT),
        (true, libc::SIGINT),
        (false, libc::SIGTERM),
        (true, libc::SIGHUP),
    ] {
        let mut child = start_slow(&d, close_stdin);
        // Kept open: the command must not need its end to stop.
        let stdin = child.stdin.take();
        signal(&child, sig);
        let out = child.wait_with_output().unwrap();
        drop(stdin);
        assert!(!out.status.success());
        assert!(stderr(&out).contains("interrupted"), "{}", stderr(&out));
        assert_eq!(copies(&d.sb), Vec::<PathBuf>::new(), "{close_stdin} {sig}");
    }

    // Killed: the next command cleans up, but never a copy in use.
    let mut in_use = start_slow(&d, true);
    signal(&in_use, libc::SIGKILL);
    in_use.wait().unwrap();
    assert_eq!(copies(&d.sb).len(), 1);
    let other = start_slow(&d, true);
    void(&d.sb, &["inbox"], b"");
    assert!(!copies(&d.sb).is_empty());
    signal(&other, libc::SIGINT);
    other.wait_with_output().unwrap();
    assert!(void(&d.sb, &["inbox"], b"").status.success());
    assert_eq!(copies(&d.sb), Vec::<PathBuf>::new());
    assert!(d.take().is_empty());
    d.stop().await;
}

/// Without a daemon, the command sends by itself. LinkedIn through Unipile is
/// the service whose address can be a mock server.
#[tokio::test(flavor = "multi_thread")]
async fn stdin_is_sent_without_a_daemon() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let api = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/v1/chats/chat-1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "m9"})))
        .expect(1)
        .mount(&api)
        .await;
    let sb = SeededStore::new();
    sb.append_config(&format!(
        "[[connections]]\nid = \"li\"\ntype = \"linkedin\"\napi_key = \"k\"\ndsn = \"{}\"\naccount_id = \"a\"\n",
        api.uri()
    ));
    let send = "send --via linkedin --to linkedin_li_chat-1 --message hi --file - --file-name";
    let args: Vec<&str> = send.split(' ').chain(["a b.txt"]).collect();
    let out = void(&sb, &args, b"CONTENT");
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(json_of(&out)["data"]["id"], "m9");
    let body = &api.received_requests().await.unwrap()[0].body;
    let body = String::from_utf8_lossy(body);
    assert!(
        body.contains("CONTENT") && body.contains("a b.txt"),
        "{body}"
    );
    assert_eq!(copies(&sb), Vec::<PathBuf>::new());

    // A stream over the limit is refused before the service is asked.
    let out = void(&sb, &args, &vec![0; 21 * 1024 * 1024]);
    assert!(stderr(&out).contains("20 MB"), "{}", stderr(&out));
    assert_eq!(api.received_requests().await.unwrap().len(), 1);
    assert_eq!(copies(&sb), Vec::<PathBuf>::new());
}
