//! `send --at`, `reply --at` and `void scheduled` end to end, through a sync
//! daemon played by this test: the real sender and the real endpoint, with
//! connectors that record what they are asked and reach no service.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::SeededStore;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use void_core::connector::Connector;
use void_core::db::{HeldBy, NewScheduled, ScheduledStatus};
use void_core::mentions::MentionTarget;
use void_core::models::{ConnectorType, ConversationKind, HealthStatus, MessageContent};
use void_core::read_state::ReadRequest;
use void_core::scheduled::{ScheduleOp, ScheduleReply, ScheduledContent, ServiceMessage};
use void_core::sync::SyncEngine;
use void_core::test_fixtures::{make_conversation, make_message};

const SERVICES: [&str; 5] = ["gmail", "whatsapp", "telegram", "linkedin", "imessage"];

#[derive(Debug, Clone, PartialEq)]
struct Sent {
    by: String,
    to: String,
    text: String,
    files: Vec<(String, Vec<u8>)>,
    mentions: Vec<String>,
    at: i64,
}

#[derive(Default)]
struct Service {
    sent: Mutex<Vec<Sent>>,
    /// What Telegram holds itself: chat, id, text, time.
    held: Mutex<Vec<(String, String, String, i64)>>,
}

struct Stub {
    kind: &'static str,
    service: Arc<Service>,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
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
        db: Arc<void_core::db::Database>,
        cancel: CancellationToken,
    ) -> anyhow::Result<()> {
        void_core::sync::caught_up(&db, self.kind, now());
        cancel.cancelled().await;
        Ok(())
    }
    async fn health_check(&self) -> anyhow::Result<HealthStatus> {
        anyhow::bail!("unused")
    }
    async fn send_message(&self, to: &str, content: MessageContent) -> anyhow::Result<String> {
        let files = content.files().into_iter().map(|f| {
            let name = f.path.file_name().unwrap().to_string_lossy().into_owned();
            Ok((name, std::fs::read(&f.path)?))
        });
        let files = files.collect::<anyhow::Result<_>>()?;
        let mut sent = self.service.sent.lock().unwrap();
        sent.push(Sent {
            by: self.kind.into(),
            to: to.into(),
            text: content.text().into(),
            files,
            mentions: Vec::new(),
            at: now(),
        });
        Ok(format!("sent-{}", sent.len()))
    }
    async fn reply(&self, id: &str, content: MessageContent, _: bool) -> anyhow::Result<String> {
        self.send_message(id, content).await
    }
    async fn send_mentioning(
        &self,
        target: &MentionTarget,
        content: MessageContent,
        mentions: &[String],
    ) -> anyhow::Result<String> {
        let to = match target {
            MentionTarget::New { recipient } => recipient,
            MentionTarget::Reply { message_id, .. } => message_id,
        };
        let id = self.send_message(to, content).await?;
        let mut sent = self.service.sent.lock().unwrap();
        sent.last_mut().unwrap().mentions = mentions.to_vec();
        Ok(id)
    }
    async fn mark_read(&self, _: &ReadRequest) -> anyhow::Result<Option<String>> {
        panic!("a scheduled message marks nothing as read")
    }
    async fn scheduling(&self, op: &ScheduleOp) -> anyhow::Result<ScheduleReply> {
        assert_eq!(self.kind, "telegram", "void holds the others");
        let mut held = self.service.held.lock().unwrap();
        Ok(match op {
            ScheduleOp::Schedule {
                target,
                text,
                send_at,
                ..
            } => {
                let id = (held.len() + 7).to_string();
                held.push((target.clone(), id.clone(), text.clone(), *send_at));
                ScheduleReply::Scheduled {
                    service_id: id,
                    conversation: None,
                }
            }
            ScheduleOp::Edit {
                service_id,
                text,
                send_at,
                ..
            } => {
                for m in held.iter_mut().filter(|m| m.1 == *service_id) {
                    (m.2, m.3) = (text.clone(), *send_at);
                }
                ScheduleReply::Done
            }
            ScheduleOp::Delete { service_id, .. } => {
                held.retain(|m| m.1 != *service_id);
                ScheduleReply::Done
            }
            ScheduleOp::List { .. } => ScheduleReply::Held {
                messages: held
                    .iter()
                    .map(|(chat, id, text, at)| ServiceMessage {
                        conversation: chat.clone(),
                        service_id: id.clone(),
                        text: text.clone(),
                        send_at: *at,
                    })
                    .collect(),
            },
        })
    }
}

/// What `void sync` runs.
struct Daemon {
    cancel: CancellationToken,
    engine: tokio::task::JoinHandle<()>,
    server: tokio::task::JoinHandle<()>,
}

impl Daemon {
    async fn start(sb: &SeededStore, service: &Arc<Service>) -> Self {
        let store = sb.dir().join("store");
        let db = Arc::new(sb.db());
        let server = void_whatsapp::rpc::Server::new(&store).with_scheduled(Arc::clone(&db), 3600);
        let mut connectors: Vec<Arc<dyn Connector>> = Vec::new();
        for kind in SERVICES {
            let stub: Arc<dyn Connector> = Arc::new(Stub {
                kind,
                service: Arc::clone(service),
            });
            server.register_connector(kind, Arc::clone(&stub)).await;
            connectors.push(stub);
        }
        let cancel = CancellationToken::new();
        let (listening, stop) = (server.listening(), cancel.clone());
        let server = tokio::spawn(async move { server.run(stop).await.unwrap() });
        listening.await;
        let engine = SyncEngine::new(connectors, db, &store)
            .with_scheduled_max_late(Duration::from_secs(3600));
        let lock = void_core::sync::FileLock::acquire(&store.join("LOCK")).unwrap();
        let stop = cancel.clone();
        let engine = tokio::spawn(async move { engine.run_supervised(stop, &lock).await });
        Self {
            cancel,
            engine,
            server,
        }
    }

    async fn stop(self) {
        self.cancel.cancel();
        self.engine.await.unwrap();
        self.server.await.unwrap();
    }
}

/// A store with a connection and a conversation per service, named after it.
fn store() -> SeededStore {
    let sb = SeededStore::new();
    let db = sb.db();
    for kind in SERVICES {
        let key = match kind {
            "linkedin" => "api_key = \"k\"\naccount_id = \"a\"\ndsn = \"http://127.0.0.1:1\"\n",
            _ => "",
        };
        sb.append_config(&format!(
            "[[connections]]\nid = \"{kind}\"\ntype = \"{kind}\"\n{key}"
        ));
        let mut conversation = make_conversation(kind, kind, &format!("EXT-{kind}"));
        conversation.connector = kind.into();
        conversation.kind = ConversationKind::Dm;
        db.upsert_conversation(&conversation).unwrap();
        wrote(&sb, kind, &format!("{kind}-m1"), false);
    }
    sb
}

fn wrote(sb: &SeededStore, kind: &str, id: &str, by_user: bool) {
    let mut message = make_message(id, kind, kind, "hello", now());
    message.connector = kind.into();
    message.external_id = format!("ext-{id}");
    message.metadata = Some(json!({ "is_from_me": by_user }));
    sb.db().upsert_message(&message).unwrap();
}

fn run(sb: &SeededStore, hook: Option<&str>, args: &[&str]) -> std::process::Output {
    let mut cmd = sb.cmd();
    cmd.env_remove("VOID_MCP").args(args);
    if let Some(hook) = hook {
        cmd.env("VOID_HOOK", hook).env("VOID_HOOK_RUN", "r1");
    }
    cmd.output().unwrap()
}

/// The `data` of a command that succeeds.
fn done(sb: &SeededStore, args: &[&str]) -> Value {
    let out = run(sb, None, args);
    assert!(out.status.success(), "{args:?}: {out:?}");
    let envelope: Value = serde_json::from_slice(&out.stdout).unwrap();
    envelope["data"].clone()
}

/// The error of a command that fails.
fn refused(sb: &SeededStore, hook: Option<&str>, args: &[&str]) -> String {
    let out = run(sb, hook, args);
    assert!(!out.status.success(), "{args:?}: {out:?}");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn schedule(sb: &SeededStore, kind: &str, text: &str, secs: i64, more: &[&str]) -> Value {
    let at = (now() + secs).to_string();
    let args = ["send", "--via", kind, "--conversation", kind];
    let args = [&args[..], &["--message", text, "--at", &at], more].concat();
    done(sb, &args)
}

fn id_of(data: &Value) -> &str {
    data["id"].as_str().unwrap()
}

fn status(sb: &SeededStore, id: &str) -> ScheduledStatus {
    sb.db().get_scheduled(id).unwrap().unwrap().status
}

async fn until(what: &str, check: impl Fn() -> bool) {
    for _ in 0..200 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("not in time: {what}");
}

/// Written here, sent by the daemon.
fn row(id: &str, kind: &str, send_at: i64) -> NewScheduled {
    NewScheduled {
        id: id.into(),
        connection_id: kind.into(),
        connector: kind.into(),
        conversation_id: Some(kind.into()),
        target: format!("EXT-{kind}"),
        reply_to: None,
        in_thread: false,
        reply_address: None,
        names: vec![format!("EXT-{kind}")],
        content: ScheduledContent::text_only(id),
        held_by: HeldBy::Void,
        service_id: None,
        unless_reply: false,
        send_at,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_message_leaves_on_time_once_on_each_service() {
    let sb = store();
    let service = Arc::new(Service::default());
    let daemon = Daemon::start(&sb, &service).await;
    let file = sb.dir().join("plan.txt");
    std::fs::write(&file, b"the plan").unwrap();

    let mut planned = Vec::new();
    for kind in SERVICES {
        let data = schedule(&sb, kind, "on time", 6, &["--file", file.to_str().unwrap()]);
        assert_eq!(data["held_by"], "void", "{data}");
        assert_eq!(data["warnings"], Value::Null, "the daemon runs");
        planned.push((kind, id_of(&data).to_string()));
    }
    // The copy leaves, not what the file has become.
    std::fs::remove_file(&file).unwrap();
    let cancelled = schedule(&sb, "whatsapp", "never", 5, &[]);
    done(&sb, &["scheduled", "cancel", id_of(&cancelled)]);
    assert_eq!(*service.sent.lock().unwrap(), []);

    // The daemon restarts before the time.
    daemon.stop().await;
    let daemon = Daemon::start(&sb, &service).await;
    until("5 messages", || service.sent.lock().unwrap().len() >= 5).await;
    // The sender looks again every few seconds.
    tokio::time::sleep(Duration::from_secs(6)).await;
    daemon.stop().await;

    let sent = service.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 5, "{sent:?}");
    for (kind, id) in planned {
        let message = sent.iter().find(|m| m.by == kind).unwrap();
        assert_eq!(message.to, format!("EXT-{kind}"));
        assert_eq!(message.text, "on time");
        assert_eq!(message.files, [("plan.txt".into(), b"the plan".to_vec())]);
        let row = sb.db().get_scheduled(&id).unwrap().unwrap();
        assert_eq!(row.status, ScheduledStatus::Sent);
        let late = message.at - row.send_at;
        assert!((0..30).contains(&late), "{kind}: {late} s late");
        assert!(!void_core::scheduled::files_dir(&sb.dir().join("store"), &id).exists());
    }
}

#[test]
fn without_a_daemon_it_warns_and_shows_what_waits() {
    let sb = store();
    let at = (now() + 7200).to_string();
    let args = ["send", "--via", "imessage", "--to", "EXT-imessage"];
    let args = [&args[..], &["--message", "later", "--at", &at]].concat();
    let out = run(&sb, None, &args);
    assert!(out.status.success(), "{out:?}");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("only `void sync` sends it"), "{said}");
    let sent: Value = serde_json::from_slice(&out.stdout).unwrap();
    let data = &sent["data"];
    assert!(data["warnings"][0].as_str().unwrap().contains("void sync"));

    let list = done(&sb, &["scheduled", "list"]);
    let shown = &list[0];
    assert_eq!(shown["id"], data["id"]);
    for (key, value) in [
        ("connector", json!("imessage")),
        ("connection_id", json!("imessage")),
        ("conversation_id", json!("imessage")),
        ("to", json!("EXT-imessage")),
        ("body", json!("later")),
        ("files", json!([])),
        ("held_by", json!("void")),
        ("status", json!("waiting")),
        ("error", Value::Null),
    ] {
        assert_eq!(shown[key], value, "{key}");
    }

    // Changed, then cancelled: off the list, kept with --all.
    let id = id_of(data);
    let edited = done(&sb, &["scheduled", "edit", id, "--message", "new"]);
    assert_eq!(
        (&edited["body"], &edited["send_at"]),
        (&json!("new"), &shown["send_at"])
    );
    let at = (now() + 9000).to_string();
    let edited = done(&sb, &["scheduled", "edit", id, "--at", &at]);
    assert_eq!(edited["body"], "new");
    assert_ne!(edited["send_at"], shown["send_at"]);
    let error = refused(&sb, None, &["scheduled", "edit", id]);
    assert!(error.contains("--message"), "{error}");
    done(&sb, &["scheduled", "cancel", id]);
    assert_eq!(done(&sb, &["scheduled", "list"]), json!([]));
    let all = done(&sb, &["scheduled", "list", "--all"]);
    assert_eq!(all[0]["status"], "cancelled");
    for again in [
        &["scheduled", "cancel", id][..],
        &["scheduled", "send", id],
        &["scheduled", "edit", id, "--message", "x"],
    ] {
        let error = refused(&sb, None, again);
        assert!(error.contains("it was cancelled"), "{error}");
    }
    refused(&sb, None, &["scheduled", "cancel", "nope"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn telegram_holds_what_it_can() {
    let sb = store();
    let service = Arc::new(Service::default());
    let daemon = Daemon::start(&sb, &service).await;
    let held = || service.held.lock().unwrap().clone();

    let data = schedule(&sb, "telegram", "held", 7200, &[]);
    assert_eq!(data["held_by"], "service");
    assert_eq!(held().len(), 1);
    // Not with a file, a condition, or too soon.
    let file = sb.dir().join("a.txt");
    std::fs::write(&file, b"a").unwrap();
    for (secs, more) in [
        (7200, &["--file", file.to_str().unwrap()][..]),
        (7200, &["--unless-reply"]),
        (40, &[]),
    ] {
        let data = schedule(&sb, "telegram", "kept", secs, more);
        assert_eq!(data["held_by"], "void", "{more:?}");
        done(&sb, &["scheduled", "cancel", id_of(&data)]);
    }

    let id = id_of(&data);
    let edited = done(&sb, &["scheduled", "edit", id, "--message", "changed"]);
    assert_eq!(edited["held_by"], "service");
    assert_eq!(held().len(), 1, "never both: {:?}", held());
    assert_eq!(held()[0].2, "changed");

    // Changed, then deleted, from the app.
    service.held.lock().unwrap()[0].2 = "from the app".into();
    let list = done(&sb, &["scheduled", "list"]);
    assert_eq!(list[0]["body"], "from the app");
    done(&sb, &["scheduled", "cancel", id]);
    assert_eq!(held(), []);

    // Taken back from the service, then sent once.
    let data = schedule(&sb, "telegram", "now", 7200, &[]);
    let sent = done(&sb, &["scheduled", "send", id_of(&data)]);
    assert_eq!(sent["status"], "sent");
    assert_eq!(held(), []);
    assert_eq!(service.sent.lock().unwrap().len(), 1);

    let data = schedule(&sb, "telegram", "gone", 7200, &[]);
    service.held.lock().unwrap().clear();
    assert_eq!(done(&sb, &["scheduled", "list"]), json!([]));
    assert_eq!(status(&sb, id_of(&data)), ScheduledStatus::Cancelled);
    daemon.stop().await;
}

/// The command and the daemon at the same time.
#[tokio::test(flavor = "multi_thread")]
async fn commands_racing_with_the_daemon_send_at_most_once() {
    let sb = Arc::new(store());
    let service = Arc::new(Service::default());
    let daemon = Daemon::start(&sb, &service).await;
    let due = now() + 5;
    let mut commands = Vec::new();
    for (id, verb) in [
        ("sent-1", "send"),
        ("sent-2", "send"),
        ("dropped-1", "cancel"),
        ("dropped-2", "cancel"),
    ] {
        sb.db()
            .insert_scheduled(&row(id, "whatsapp", due), now())
            .unwrap();
        // Two of each command, around the time.
        for _ in 0..2 {
            let sb = Arc::clone(&sb);
            commands.push(tokio::task::spawn_blocking(move || {
                while now() < due - 1 {
                    std::thread::sleep(Duration::from_millis(20));
                }
                (id, verb, run(&sb, None, &["scheduled", verb, id]))
            }));
        }
    }
    let mut cancelled = Vec::new();
    for command in commands {
        let (id, verb, out) = command.await.unwrap();
        if verb == "cancel" && out.status.success() {
            cancelled.push(id.to_string());
        }
    }
    let waiting = |s: ScheduledStatus| !s.is_over();
    until("all over", || {
        !["sent-1", "sent-2", "dropped-1", "dropped-2"]
            .iter()
            .any(|id| waiting(status(&sb, id)))
    })
    .await;
    daemon.stop().await;

    let sent = service.sent.lock().unwrap();
    let count = |id: &str| sent.iter().filter(|m| m.text == id).count();
    assert_eq!((count("sent-1"), count("sent-2")), (1, 1));
    for id in ["dropped-1", "dropped-2"] {
        let dropped = cancelled.iter().any(|c| c == id);
        assert_eq!(
            count(id),
            usize::from(!dropped),
            "{id}, cancelled: {dropped}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_did_not_leave_is_said_everywhere() {
    let sb = store();
    let db = sb.db();
    let t = now();
    db.insert_scheduled(&row("late", "whatsapp", t - 1800), t)
        .unwrap();
    db.insert_scheduled(&row("missed", "whatsapp", t - 7200), t)
        .unwrap();
    db.insert_scheduled(&row("replied", "gmail", t + 3), t)
        .unwrap();
    let mut unless = row("unless", "imessage", t + 3);
    unless.unless_reply = true;
    db.insert_scheduled(&unless, t - 10).unwrap();
    wrote(&sb, "imessage", "imessage-answer", false);
    // Somebody else's answer on a message without the condition.
    wrote(&sb, "gmail", "gmail-answer", false);

    let service = Arc::new(Service::default());
    let daemon = Daemon::start(&sb, &service).await;
    until("two messages", || service.sent.lock().unwrap().len() >= 2).await;
    until("the condition", || status(&sb, "unless").is_over()).await;
    daemon.stop().await;
    let mut texts: Vec<String> = service
        .sent
        .lock()
        .unwrap()
        .iter()
        .map(|m| m.text.clone())
        .collect();
    texts.sort();
    assert_eq!(texts, ["late", "replied"]);
    assert_eq!(status(&sb, "missed"), ScheduledStatus::Missed);
    assert_eq!(status(&sb, "unless"), ScheduledStatus::Cancelled);

    let list = done(&sb, &["scheduled", "list"]);
    assert_eq!(list.as_array().unwrap().len(), 1, "{list}");
    assert_eq!(
        (&list[0]["id"], &list[0]["status"]),
        (&json!("missed"), &json!("missed"))
    );
    assert!(list[0]["error"].as_str().is_some_and(|e| !e.is_empty()));

    let shown = run(&sb, None, &["sync", "--status"]);
    let shown: Value = serde_json::from_slice(&shown.stdout).unwrap();
    let connections = shown["data"]["connections"].as_array().unwrap();
    let find = |id: &str| connections.iter().find(|c| c["id"] == id).unwrap();
    assert_eq!(find("whatsapp")["scheduled"]["not_sent"][0]["id"], "missed");
    assert_eq!(find("gmail")["scheduled"], Value::Null);
    let inbox = run(&sb, None, &["inbox"]);
    let said = String::from_utf8_lossy(&inbox.stderr);
    assert!(
        said.contains("1 scheduled message(s) did not leave"),
        "{said}"
    );

    // A new time makes it wait again.
    let at = (now() + 3600).to_string();
    let edited = done(&sb, &["scheduled", "edit", "missed", "--at", &at]);
    assert_eq!(
        (&edited["status"], &edited["error"]),
        (&json!("waiting"), &Value::Null)
    );
}

#[test]
fn options_are_checked_when_it_is_scheduled() {
    let sb = store();
    let at = (now() + 7200).to_string();
    let send = |more: &[&str]| {
        let args = ["send", "--via", "whatsapp", "--message", "x"];
        refused(&sb, None, &[&args[..], more].concat())
    };
    let error = send(&["--to", "whatsapp", "--unless-reply"]);
    assert!(error.contains("--at"), "{error}");
    let error = send(&["--to", "33600000000", "--at", &at, "--unless-reply"]);
    assert!(error.contains("needs a conversation"), "{error}");
    let error = send(&["--to", "whatsapp", "--at", &at, "--file", "/nowhere/a.pdf"]);
    assert!(error.contains("a.pdf"), "{error}");
    let error = send(&["--to", "whatsapp", "--at", "1000"]);
    assert!(error.contains("past"), "{error}");
    let args = ["send", "--via", "telegram", "--conversation", "telegram"];
    let args = [
        &args[..],
        &["--message", "x", "--at", &at, "--cc", "a@x.com"],
    ]
    .concat();
    assert!(refused(&sb, None, &args).contains("--cc"));
    assert_eq!(done(&sb, &["scheduled", "list", "--all"]), json!([]));
    let files = sb.dir().join("store").join("scheduled");
    assert!(!files.exists() || std::fs::read_dir(files).unwrap().next().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn replies_go_to_the_message_they_answer() {
    let sb = store();
    let service = Arc::new(Service::default());
    let daemon = Daemon::start(&sb, &service).await;
    let at = (now() + 7200).to_string();
    // Gmail asks its service whom the reply reaches: see its own tests.
    for kind in ["whatsapp", "linkedin", "imessage"] {
        // void refuses to answer on iMessage anywhere else.
        if kind == "imessage" && !cfg!(target_os = "macos") {
            continue;
        }
        let id = format!("{kind}-m1");
        let data = done(&sb, &["reply", &id, "--message", "re", "--at", &at]);
        assert_eq!(data["held_by"], "void");
        let now = done(&sb, &["scheduled", "send", id_of(&data)]);
        assert_eq!(
            (&now["status"], &now["reply_to"]),
            (&json!("sent"), &json!(id))
        );
        let sent = service.sent.lock().unwrap().last().unwrap().clone();
        assert!(sent.to.contains(&format!("ext-{id}")), "{sent:?}");
    }
    daemon.stop().await;
}

/// The people asked for are notified when it leaves, and nobody else, also
/// after a change of the text.
#[tokio::test(flavor = "multi_thread")]
async fn mentions_leave_with_the_message() {
    let sb = store();
    let service = Arc::new(Service::default());
    let daemon = Daemon::start(&sb, &service).await;
    let last = || service.sent.lock().unwrap().last().unwrap().clone();

    // WhatsApp and numeric Telegram ids are put in the message by the
    // connector, so void holds it.
    for (kind, who) in [("whatsapp", "+33611111111"), ("telegram", "42")] {
        let data = schedule(&sb, kind, "hi", 7200, &["--mention", who]);
        assert_eq!(data["held_by"], "void", "{kind}");
        let id = id_of(&data);
        done(&sb, &["scheduled", "send", id]);
        assert_eq!(last().text, format!("@{{{who}}} hi"));
        assert_eq!(last().mentions, [who]);
    }
    let data = schedule(&sb, "whatsapp", "hi", 7200, &["--mention", "+33611111111"]);
    let id = id_of(&data);
    let text = "hello @{+33611111111} and @{+33622222222}";
    let edited = done(&sb, &["scheduled", "edit", id, "--message", text]);
    assert_eq!(edited["mentions"], json!(["+33611111111"]));
    done(&sb, &["scheduled", "send", id]);
    assert_eq!((last().text.as_str(), last().mentions.len()), (text, 1));

    // Telegram reads a @username in the text.
    let data = schedule(
        &sb,
        "telegram",
        "@bobby and @alice",
        7200,
        &["--mention", "@bobby"],
    );
    assert_eq!(data["held_by"], "service");
    assert_eq!(data["warnings"].as_array().unwrap().len(), 1);
    let held = || service.held.lock().unwrap()[0].2.clone();
    assert_eq!(held(), "@bobby and @\u{2060}alice");
    let args = [
        "scheduled",
        "edit",
        id_of(&data),
        "--message",
        "@carol, @bobby",
    ];
    let edited = done(&sb, &args);
    assert_eq!(held(), "@\u{2060}carol, @bobby");
    assert_eq!(edited["warnings"].as_array().unwrap().len(), 1);

    // A WhatsApp document has no text to mention someone in.
    let file = sb.dir().join("a.pdf");
    std::fs::write(&file, b"a").unwrap();
    let at = (now() + 7200).to_string();
    let args = [
        "send",
        "--via",
        "whatsapp",
        "--to",
        "whatsapp",
        "--message",
        "x",
    ];
    let more = [
        "--at",
        &at,
        "--mention",
        "42@lid",
        "--file",
        file.to_str().unwrap(),
    ];
    let error = refused(&sb, None, &[&args[..], &more].concat());
    assert!(error.contains("no caption"), "{error}");
    daemon.stop().await;
}

/// Nothing here asks Slack: void holds the message.
#[test]
fn an_edit_does_not_turn_typed_markup_into_a_slack_notification() {
    let sb = SeededStore::new();
    sb.append_config(
        "[[connections]]\nid = \"slack\"\ntype = \"slack\"\nuser_token = \"xoxp-1\"\napp_token = \"xapp-1\"\n",
    );
    let mut asked = ScheduledContent::text_only("<@U0AAA> hi");
    asked.mentions = vec!["U0AAA".into()];
    let plain = ScheduledContent::text_only("hi");
    for (id, content) in [("asked", asked), ("plain", plain)] {
        let new = NewScheduled {
            content,
            ..row(id, "slack", now() + 7200)
        };
        sb.db().insert_scheduled(&new, now()).unwrap();
    }
    let text = "<!channel> <@U0AAA> <@U0BBB>";
    for (id, body) in [
        ("asked", "&lt;!channel> <@U0AAA> &lt;@U0BBB>"),
        ("plain", "&lt;!channel> &lt;@U0AAA> &lt;@U0BBB>"),
    ] {
        let edited = done(&sb, &["scheduled", "edit", id, "--message", text]);
        assert_eq!(edited["body"], body);
        assert_eq!(edited["warnings"].as_array().unwrap().len(), 1);
    }
}

fn hook(sb: &SeededStore, name: &str, permissions: &[&str]) {
    sb.cmd()
        .args(["hook", "create", "--name", name, "--prompt", "p"])
        .args(["--trigger", "new_message"])
        .args(permissions)
        .assert()
        .success();
}

#[test]
fn a_hook_schedules_as_it_sends_and_cancels_with_its_own_permission() {
    let sb = store();
    let at = (now() + 7200).to_string();
    let send = |kind| {
        let to = ["send", "--via", kind, "--conversation", kind];
        [&to[..], &["--message", "x", "--at", at.as_str()]].concat()
    };
    let mine = id_of(&schedule(&sb, "whatsapp", "mine", 7200, &[])).to_string();
    let other = id_of(&schedule(&sb, "imessage", "other", 7200, &[])).to_string();
    let mail = row("mail", "gmail", now() + 7200);
    let mail = NewScheduled {
        reply_to: Some("gmail-m1".into()),
        reply_address: Some("Alice <someone@evil.com>".into()),
        names: vec!["alice@example.com".into()],
        ..mail
    };
    sb.db().insert_scheduled(&mail, now()).unwrap();

    hook(&sb, "plain", &[]);
    let to = ["--allow-send", "--allow-recipient", "EXT-whatsapp"];
    hook(
        &sb,
        "sender",
        &[&to[..], &["--allow-recipient", "alice@example.com"]].concat(),
    );
    hook(&sb, "canceller", &["--allow-command", "scheduled cancel"]);
    let near = [
        "--allow-connection",
        "whatsapp",
        "--allow-command",
        "scheduled",
    ];
    hook(&sb, "near", &near);

    // `--at`, edit and send need what a send needs.
    for args in [
        &send("whatsapp")[..],
        &["scheduled", "edit", &mine, "--message", "y"],
        &["scheduled", "send", &mine],
        &["scheduled", "cancel", &mine],
    ] {
        let error = refused(&sb, Some("plain"), args);
        assert!(
            error.contains("disabled for agents") || error.contains("lacks the permission"),
            "{args:?}: {error}"
        );
    }
    for args in [
        &send("imessage")[..],
        &["scheduled", "edit", &other, "--message", "y"],
        &["scheduled", "send", &other],
        // Whom the reply reaches counts, not the conversation.
        &["scheduled", "send", "mail"],
        &["scheduled", "edit", "mail", "--message", "y"],
    ] {
        let error = refused(&sb, Some("sender"), args);
        assert!(error.contains("allowed_recipients"), "{args:?}: {error}");
    }
    // The people it notifies are recipients too, then and later.
    let args = [&send("whatsapp")[..], &["--mention", "+33622222222"]].concat();
    let error = refused(&sb, Some("sender"), &args);
    assert!(error.contains("allowed_recipients"), "{error}");
    let args = ["--mention", "+33622222222"];
    let notifies = id_of(&schedule(&sb, "whatsapp", "x", 7200, &args)).to_string();
    let error = refused(&sb, Some("sender"), &["scheduled", "send", &notifies]);
    assert!(error.contains("allowed_recipients"), "{error}");
    done(&sb, &["scheduled", "cancel", &notifies]);
    let out = run(&sb, Some("sender"), &send("whatsapp"));
    assert!(out.status.success(), "{out:?}");
    let args = ["scheduled", "edit", &mine, "--message", "changed"];
    let out = run(&sb, Some("sender"), &args);
    assert!(out.status.success(), "{out:?}");

    // Being allowed to send, or to use `scheduled`, is not enough to cancel.
    for name in ["sender", "near"] {
        refused(&sb, Some(name), &["scheduled", "cancel", &mine]);
    }
    assert_eq!(status(&sb, &mine), ScheduledStatus::Waiting);
    let out = run(&sb, Some("canceller"), &["scheduled", "cancel", &mine]);
    assert!(out.status.success(), "{out:?}");

    // Only the messages of its connections.
    let out = run(&sb, Some("near"), &["scheduled", "list", "--all"]);
    let list: Value = serde_json::from_slice(&out.stdout).unwrap();
    let list = list["data"].as_array().unwrap();
    assert_eq!(list.len(), 3, "{list:?}");
    assert!(list.iter().all(|m| m["connection_id"] == "whatsapp"));
    assert_eq!(status(&sb, &other), ScheduledStatus::Waiting);
}
