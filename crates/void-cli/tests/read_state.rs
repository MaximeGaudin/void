//! `void read` and `void unread` end to end, through a sync daemon played by
//! this test: the real endpoint, with connectors that record what they are
//! asked and reach no service.

mod common;

use std::sync::{Arc, Mutex};

use common::SeededStore;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use void_core::connector::Connector;
use void_core::models::{ConnectorType, HealthStatus, MessageContent};
use void_core::read_state::{ReadMessage, ReadRequest};
use void_core::test_fixtures::{make_conversation, make_message};

const SERVICES: [&str; 4] = ["slack", "gmail", "telegram", "whatsapp"];

type Marks = Arc<Mutex<Vec<(&'static str, bool, ReadRequest)>>>;

struct Stub {
    kind: &'static str,
    marks: Marks,
}

impl Stub {
    fn mark(&self, unread: bool, request: &ReadRequest) -> anyhow::Result<Option<String>> {
        if request.external_id.ends_with("-refused") {
            anyhow::bail!("not now");
        }
        let mark = (self.kind, unread, request.clone());
        self.marks.lock().unwrap().push(mark);
        Ok((self.kind == "whatsapp").then(|| "no blue tick".to_string()))
    }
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
    async fn reply(&self, _: &str, _: MessageContent, _: bool) -> anyhow::Result<String> {
        Ok("sent".into())
    }
    async fn mark_read(&self, request: &ReadRequest) -> anyhow::Result<Option<String>> {
        self.mark(false, request)
    }
    async fn mark_unread(&self, request: &ReadRequest) -> anyhow::Result<Option<String>> {
        self.mark(true, request)
    }
}

struct Daemon {
    sb: SeededStore,
    marks: Marks,
    cancel: CancellationToken,
    server: tokio::task::JoinHandle<()>,
    _lock: void_core::sync::FileLock,
}

impl Daemon {
    async fn start() -> Self {
        let sb = SeededStore::new();
        let store = sb.dir().join("store");
        let marks = Marks::default();
        let server = void_whatsapp::rpc::Server::new(&store);
        for kind in SERVICES {
            sb.append_config(&format!(
                "[[connections]]\nid = \"{kind}\"\ntype = \"{kind}\"\n"
            ));
            let marks = Arc::clone(&marks);
            server
                .register_connector(kind, Arc::new(Stub { kind, marks }))
                .await;
            add_conversation(&sb, kind);
        }
        let cancel = CancellationToken::new();
        let listening = server.listening();
        let stop = cancel.clone();
        let server = tokio::spawn(async move { server.run(stop).await.unwrap() });
        listening.await;
        let lock = store.join(void_core::sync::LOCK_FILE);
        Self {
            sb,
            marks,
            cancel,
            server,
            _lock: void_core::sync::FileLock::acquire(&lock).unwrap(),
        }
    }

    async fn stop(self) {
        self.cancel.cancel();
        self.server.await.unwrap();
    }

    fn marks(&self) -> Vec<(&'static str, bool, ReadRequest)> {
        std::mem::take(&mut *self.marks.lock().unwrap())
    }
}

fn void(sb: &SeededStore, args: &[&str]) -> (bool, Value) {
    let out = sb.cmd().env_remove("VOID_MCP").args(args).output().unwrap();
    let json = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{args:?}: {out:?}"));
    (out.status.success(), json)
}

fn ids(envelope: &Value) -> Vec<&str> {
    let rows = envelope["data"].as_array().unwrap();
    rows.iter().map(|r| r["id"].as_str().unwrap()).collect()
}

/// Conversation `<kind>` with three messages of Bob, `<kind>-1` to `<kind>-3`,
/// all unread.
fn add_conversation(sb: &SeededStore, kind: &str) {
    let db = sb.db();
    let mut conversation = make_conversation(kind, kind, &format!("EXT-{kind}"));
    conversation.connector = kind.into();
    conversation.unread_count = Some(0);
    db.upsert_conversation(&conversation).unwrap();
    for n in 1..=3 {
        let id = format!("{kind}-{n}");
        let mut message = make_message(&id, kind, kind, "hello", 1_700_000_000 + n);
        message.connector = kind.into();
        message.external_id = n.to_string();
        message.sender = "bob".into();
        message.is_from_me = Some(false);
        message.is_read = Some(false);
        db.upsert_message(&message).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn read_marks_up_to_a_message_or_the_whole_conversation() {
    let daemon = Daemon::start().await;
    for kind in SERVICES {
        let message = format!("{kind}-2");
        let (ok, answer) = void(&daemon.sb, &["read", &message]);
        assert!(ok, "{answer}");
        let mut expected = json!({
            "target": message, "message_id": message, "conversation_id": kind,
            "is_read": true, "unread_count": 1, "remote_synced": true,
        });
        if kind == "whatsapp" {
            expected["warning"] = "no blue tick".into();
        }
        assert_eq!(answer["data"], json!([expected]));

        let (ok, answer) = void(&daemon.sb, &["read", kind]);
        assert!(ok, "{answer}");
        let row = &answer["data"][0];
        assert_eq!(row["message_id"], format!("{kind}-3"));
        assert_eq!(
            (&row["is_read"], &row["unread_count"]),
            (&json!(true), &json!(0))
        );

        let marks = daemon.marks();
        let named = |ids: &[&str]| -> Vec<ReadMessage> {
            let message = |id: &&str| ReadMessage {
                external_id: id.to_string(),
                sender: "bob".into(),
            };
            ids.iter().map(message).collect()
        };
        assert_eq!(marks.len(), 2, "{marks:?}");
        assert_eq!(
            marks[0],
            (
                kind,
                false,
                ReadRequest {
                    conversation_external_id: format!("EXT-{kind}"),
                    external_id: "2".into(),
                    timestamp: 1_700_000_002,
                    messages: named(&["1", "2"]),
                }
            )
        );
        // Not those that were read already.
        assert_eq!(marks[1].2.messages, named(&["3"]));
    }

    // Messages say it, and `--unread` filters on it.
    let (_, answer) = void(&daemon.sb, &["unread", "slack-2", "gmail-3"]);
    assert_eq!(answer["data"][0]["unread_count"], 2, "{answer}");
    assert_eq!(answer["data"][1]["unread_count"], 1, "{answer}");
    let marks = daemon.marks();
    assert!(marks.iter().all(|(_, unread, _)| *unread) && marks.len() == 2);
    let (_, inbox) = void(&daemon.sb, &["inbox", "--unread"]);
    let mut unread = ids(&inbox);
    unread.sort();
    assert_eq!(unread, ["gmail-3", "slack-2", "slack-3"]);
    assert!(inbox["data"][0]["is_read"] == false);
    let (_, conversations) = void(&daemon.sb, &["conversations", "--unread"]);
    let mut unread = ids(&conversations);
    unread.sort();
    assert_eq!(unread, ["gmail", "slack"]);

    // Telegram marks the chat: its last message is the unread one.
    let (_, answer) = void(&daemon.sb, &["unread", "telegram-1"]);
    assert_eq!(answer["data"][0]["message_id"], "telegram-3", "{answer}");
    assert_eq!(answer["data"][0]["unread_count"], 1);
    daemon.stop().await;
}

/// Nothing but `void read` tells a service that something was read.
#[tokio::test(flavor = "multi_thread")]
async fn no_other_command_marks_as_read() {
    let daemon = Daemon::start().await;
    for args in [
        &["inbox"][..],
        &["conversations"],
        &["messages", "whatsapp"],
        &["message", "whatsapp-3"],
        &["search", "hello"],
        &["reply", "whatsapp-3", "--message", "hi"],
        &["archive", "telegram-3"],
    ] {
        let out = daemon.sb.cmd().env_remove("VOID_MCP").args(args).output();
        out.unwrap();
    }
    assert!(daemon.marks().is_empty());
    for kind in ["whatsapp", "telegram"] {
        let conversation = daemon.sb.db().get_conversation(kind).unwrap().unwrap();
        assert_eq!(conversation.unread_count, Some(3), "{kind}");
    }
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn what_the_service_refuses_stays_unread() {
    let daemon = Daemon::start().await;
    let db = daemon.sb.db();
    let mut message = db.get_message("slack-3").unwrap().unwrap();
    message.id = "slack-4".into();
    message.external_id = "4-refused".into();
    message.timestamp += 1;
    db.upsert_message(&message).unwrap();
    let (ok, answer) = void(&daemon.sb, &["read", "slack-4", "gmail"]);
    assert!(!ok);
    let (refused, done) = (&answer["data"][0], &answer["data"][1]);
    assert_eq!(refused["remote_error"], "not now", "{answer}");
    assert_eq!(refused["remote_synced"], false);
    assert_eq!(
        (&refused["is_read"], &refused["unread_count"]),
        (&json!(false), &json!(4))
    );
    assert_eq!(done["unread_count"], 0);

    // WhatsApp has it, but void cannot do it; the rest of the batch is done.
    let (ok, answer) = void(&daemon.sb, &["unread", "whatsapp", "gmail", "nope"]);
    assert!(!ok);
    let error = answer["data"][0]["error"].as_str().unwrap();
    assert!(
        error.contains("cannot mark WhatsApp messages as unread"),
        "{error}"
    );
    assert_eq!(answer["data"][1]["unread_count"], 1);
    assert!(answer["data"][2]["error"]
        .as_str()
        .unwrap()
        .contains("nope"));

    // The channel is not read up to a reply in one of its threads.
    message.id = "slack-5".into();
    message.external_id = "5".into();
    message.reply_to_id = Some("slack-1".into());
    db.upsert_message(&message).unwrap();
    let (_, answer) = void(&daemon.sb, &["read", "slack-5"]);
    let error = answer["data"][0]["error"].as_str().unwrap();
    assert!(error.contains("Slack thread"), "{error}");
    daemon.stop().await;
}

#[test]
fn services_without_read_marks_are_errors_and_unknown_is_null() {
    let sb = SeededStore::new();
    for (kind, name) in [("imessage", "iMessage"), ("hackernews", "Hacker News")] {
        let db = sb.db();
        let mut conversation = make_conversation(kind, kind, kind);
        conversation.connector = kind.into();
        conversation.unread_count = None;
        db.upsert_conversation(&conversation).unwrap();
        let mut message = make_message(&format!("{kind}-m"), kind, kind, "x", 1_700_000_300);
        message.connector = kind.into();
        db.upsert_message(&message).unwrap();
        for command in ["read", "unread"] {
            let (ok, answer) = void(&sb, &[command, kind]);
            assert!(!ok);
            let error = answer["data"][0]["error"].as_str().unwrap();
            let expected = format!("cannot mark {name} messages as {command}");
            assert!(error.contains(&expected), "{error}");
        }
        let (_, messages) = void(&sb, &["messages", kind]);
        assert_eq!(messages["data"][0].get("is_read"), Some(&Value::Null));
        let (_, conversations) = void(&sb, &["conversations", "--connector", kind]);
        let row = &conversations["data"][0];
        assert_eq!(row.get("unread_count"), Some(&Value::Null), "{row}");
    }
}
