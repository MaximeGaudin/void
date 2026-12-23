//! Mentions end to end: read, sent through a sync daemon played by this test,
//! and `void members`. No service is reached.

mod common;

use std::sync::{Arc, Mutex};

use common::SeededStore;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use void_core::connector::Connector;
use void_core::db::KnownName;
use void_core::mentions::{Member, MentionKind, MentionTarget};
use void_core::models::{ConnectorType, ConversationKind, HealthStatus, Identity, MessageContent};
use void_core::test_fixtures::{make_conversation, make_message};

const SERVICES: [&str; 3] = ["slack", "whatsapp", "telegram"];

/// Text sent, and who the connector itself was asked to notify.
type Sent = (String, Vec<String>);

#[derive(Clone)]
struct Stub {
    kind: &'static str,
    sent: Arc<Mutex<Vec<Sent>>>,
}

impl Stub {
    fn record(&self, content: &MessageContent, notify: &[String]) -> anyhow::Result<String> {
        let sent = (content.text().to_string(), notify.to_vec());
        self.sent.lock().unwrap().push(sent);
        Ok("sent-1".into())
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
    async fn send_message(&self, _to: &str, content: MessageContent) -> anyhow::Result<String> {
        self.record(&content, &[])
    }
    async fn reply(
        &self,
        _message_id: &str,
        content: MessageContent,
        _in_thread: bool,
    ) -> anyhow::Result<String> {
        self.record(&content, &[])
    }
    async fn send_mentioning(
        &self,
        _target: &MentionTarget,
        content: MessageContent,
        mentions: &[String],
    ) -> anyhow::Result<String> {
        self.record(&content, mentions)
    }
    async fn members(&self, conversation: &str) -> anyhow::Result<Vec<Member>> {
        assert_eq!(conversation, format!("EXT-{}", self.kind));
        let member = |id: &str, name: Option<&str>| Member {
            id: id.into(),
            name: name.map(str::to_string),
            ..Default::default()
        };
        Ok(vec![
            member("U0ME", Some("Me")),
            member("U0AAA", None),
            member("U0BBB", Some("Bob\n<@U0ME>")),
        ])
    }
}

struct Daemon {
    sb: SeededStore,
    sent: Arc<Mutex<Vec<Sent>>>,
    cancel: CancellationToken,
    server: tokio::task::JoinHandle<()>,
    _lock: void_core::sync::FileLock,
}

impl Daemon {
    async fn start() -> Self {
        let sb = SeededStore::new();
        let store = sb.dir().join("store");
        let sent = Arc::default();
        let server = void_whatsapp::rpc::Server::new(&store);
        for kind in SERVICES {
            seed(&sb, kind);
            let stub = Stub {
                kind,
                sent: Arc::clone(&sent),
            };
            server.register_connector(kind, Arc::new(stub)).await;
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

    fn sent(&self) -> Vec<Sent> {
        std::mem::take(&mut self.sent.lock().unwrap())
    }
}

/// A connection and conversation `kind` with one message.
fn seed(sb: &SeededStore, kind: &str) {
    sb.append_config(&format!(
        "[[connections]]\nid = \"{kind}\"\ntype = \"{kind}\"\n"
    ));
    let db = sb.db();
    let mut conversation = make_conversation(kind, kind, &format!("EXT-{kind}"));
    conversation.connector = kind.into();
    conversation.kind = ConversationKind::Group;
    db.upsert_conversation(&conversation).unwrap();
    let mut message = make_message(&format!("{kind}-1"), kind, kind, "hello", 1_700_000_300);
    message.connector = kind.into();
    db.upsert_message(&message).unwrap();
}

/// The Slack connection of the user U0ME, who is in the group S0BACK.
fn seed_slack(sb: &SeededStore, body: &str) {
    seed(sb, "slack");
    let db = sb.db();
    let me = Identity {
        ids: vec!["U0ME".into()],
        name: Some("Me".into()),
        avatar_url: None,
    };
    db.record_identity("slack", "slack", &me).unwrap();
    let name = |name: &str| KnownName {
        name: Some(name.into()),
        ..Default::default()
    };
    db.remember_name("slack", MentionKind::User, "U0AAA", &name("Alice"))
        .unwrap();
    let group = KnownName {
        handle: Some("backend".into()),
        is_me: Some(true),
        ..name("Backend team")
    };
    db.remember_name("slack", MentionKind::Group, "S0BACK", &group)
        .unwrap();
    let mut message = make_message("mentions", "slack", "slack", body, 1_700_000_400);
    message.connector = "slack".into();
    db.upsert_message(&message).unwrap();
}

fn run(sb: &SeededStore, hook: Option<&str>, args: &[&str]) -> std::process::Output {
    let mut cmd = sb.cmd();
    cmd.env_remove("VOID_MCP").args(args);
    if let Some(hook) = hook {
        cmd.env("VOID_HOOK", hook).env("VOID_HOOK_RUN", "r1");
    }
    cmd.output().unwrap()
}

fn data(sb: &SeededStore, args: &[&str]) -> Value {
    let out = run(sb, None, args);
    assert!(out.status.success(), "{args:?}: {out:?}");
    serde_json::from_slice::<Value>(&out.stdout).unwrap()["data"].take()
}

fn refused(sb: &SeededStore, hook: Option<&str>, args: &[&str]) -> String {
    let out = run(sb, hook, args);
    assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
    String::from_utf8_lossy(&out.stderr).into_owned()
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
fn every_read_says_who_is_mentioned() {
    let sb = SeededStore::new();
    let body = "<@U0AAA> <!subteam^S0BACK> <#C0X|ops> <!here> <@U0NEW>";
    seed_slack(&sb, body);
    let resolved = "@Alice @backend #ops @here <@U0NEW>";
    let expected = json!([
        {"raw": "<@U0AAA>", "kind": "user", "id": "U0AAA", "name": "Alice", "is_me": false},
        {"raw": "<!subteam^S0BACK>", "kind": "group", "id": "S0BACK", "name": "backend", "is_me": true},
        {"raw": "<#C0X|ops>", "kind": "channel", "id": "C0X", "name": "ops", "is_me": false},
        {"raw": "<!here>", "kind": "everyone", "id": "here", "name": "here", "is_me": false},
        {"raw": "<@U0NEW>", "kind": "user", "id": "U0NEW", "name": null, "is_me": false},
    ]);
    for args in [
        &["inbox", "--connector", "slack"][..],
        &["messages", "slack"],
        &["messages", "slack", "--order", "desc"],
        &["messages", "--around", "mentions"],
        &["messages", "--thread", "mentions"],
        &["message", "mentions"],
        &["search", "--connection", "slack", "--conversation", "slack"],
    ] {
        for (flag, body) in [(None, body), (Some("--resolve-mentions"), resolved)] {
            let args: Vec<&str> = args.iter().copied().chain(flag).collect();
            let rows = data(&sb, &args);
            let mut rows = rows.as_array().unwrap().iter();
            let row = rows.find(|m| m["id"] == "mentions").unwrap();
            assert_eq!(row["mentions"], expected, "{args:?}");
            assert_eq!(row["body"], body, "{args:?}");
        }
    }

    let mine = data(&sb, &["inbox", "--mentions-me"]);
    assert_eq!(mine.as_array().unwrap().len(), 1, "{mine}");
    assert_eq!(mine[0]["id"], "mentions");
}

/// Both filters apply: what is unread, among what mentions the user.
#[test]
fn unread_and_mentions_me_combine() {
    let sb = SeededStore::new();
    seed_slack(&sb, "<!subteam^S0BACK> look");
    let db = sb.db();
    let mut other = make_message("plain", "slack", "slack", "no mention", 1_700_000_500);
    other.connector = "slack".into();
    db.upsert_message(&other).unwrap();
    let ids = |args: &[&str]| {
        let rows = data(&sb, &[&["inbox", "--connection", "slack"], args].concat());
        let rows = rows.as_array().unwrap().iter();
        let mut ids: Vec<String> = rows.map(|m| m["id"].as_str().unwrap().into()).collect();
        ids.sort();
        ids
    };
    let both = ["--unread", "--mentions-me"];
    assert!(ids(&both).is_empty(), "not known to be unread");
    db.set_unread_count("slack", 2).unwrap();
    assert_eq!(ids(&["--unread"]), ["mentions", "plain"]);
    assert_eq!(ids(&both), ["mentions"]);
    db.set_unread_count("slack", 1).unwrap();
    assert_eq!(ids(&["--unread"]), ["plain"]);
    assert!(ids(&both).is_empty());
    assert_eq!(ids(&["--mentions-me"]), ["mentions"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_who_is_asked_for_is_notified() {
    let daemon = Daemon::start().await;
    let sb = &daemon.sb;
    let send = |via: &str, message: &str, more: &[&str]| {
        let to = format!("EXT-{via}");
        let args = ["send", "--via", via, "--to", &to, "--message", message];
        data(sb, &[&args[..], more].concat())
    };

    // Slack: written in the text.
    let answer = send("slack", "hey <@U0AAA> <!channel>", &[]);
    assert_eq!(answer["warnings"].as_array().unwrap().len(), 1, "{answer}");
    assert_eq!(
        daemon.sent(),
        [("hey &lt;@U0AAA> &lt;!channel>".to_string(), vec![])]
    );
    let more = ["--mention", "U0AAA", "--mention-everyone", "here"];
    let answer = send("slack", "hey @{U0AAA}, @{here}", &more);
    assert!(answer.get("warnings").is_none(), "{answer}");
    assert_eq!(daemon.sent()[0].0, "hey <@U0AAA>, <!here>");

    // WhatsApp, and a Telegram person without a username: by the connector.
    let phone = "+33612345678";
    send("whatsapp", "hi @33600000000", &[]);
    send("whatsapp", "hi", &["--mention", phone]);
    data(
        sb,
        &[
            "reply",
            "telegram-1",
            "--message",
            "hi @{42}",
            "--mention",
            "42",
        ],
    );
    assert_eq!(
        daemon.sent(),
        [
            ("hi @33600000000".to_string(), vec![]),
            (format!("@{{{phone}}} hi"), vec![phone.to_string()]),
            ("hi @{42}".to_string(), vec!["42".to_string()]),
        ]
    );
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hook_mentions_only_whom_it_may_write_to() {
    let daemon = Daemon::start().await;
    let sb = &daemon.sb;
    let lists = ["--allow-send", "--allow-recipient", "EXT-slack"];
    hook(sb, "one", &lists);
    let person = ["--allow-recipient", "U0AAA", "--allow-mention-everyone"];
    hook(sb, "both", &[&lists[..], &person].concat());
    let send = [
        "send",
        "--via",
        "slack",
        "--to",
        "EXT-slack",
        "--message",
        "x",
    ];
    let reply = ["reply", "slack-1", "--message", "x"];
    let everyone = ["--mention-everyone", "channel"];
    for start in [&send[..], &reply] {
        let alice = [start, &["--mention", "U0AAA"]].concat();
        let all = [start, &everyone].concat();
        let error = refused(sb, Some("one"), &alice);
        assert!(error.contains("allowed_recipients"), "{error}");
        let error = refused(sb, Some("one"), &all);
        assert!(error.contains("allow_mention_everyone"), "{error}");
        assert_eq!(daemon.sent(), []);

        for args in [&alice, &all] {
            let out = run(sb, Some("both"), args);
            assert!(out.status.success(), "{out:?}");
        }
        let texts: Vec<String> = daemon.sent().into_iter().map(|(text, _)| text).collect();
        assert_eq!(texts, ["<@U0AAA> x", "<!channel> x"]);
    }
    // Scheduling goes to Slack itself: refused before.
    let at = ["slack", "schedule", "--to", "EXT-slack", "--message", "x"];
    let at = [&at[..], &["--at", "2099-01-01 09:00"]].concat();
    let error = refused(sb, Some("one"), &[&at[..], &everyone].concat());
    assert!(error.contains("allow_mention_everyone"), "{error}");
    let error = refused(
        sb,
        Some("one"),
        &[&at[..], &["--mention", "U0AAA"]].concat(),
    );
    assert!(error.contains("allowed_recipients"), "{error}");
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn members_are_listed_with_what_the_store_knows() {
    let daemon = Daemon::start().await;
    let sb = &daemon.sb;
    let db = sb.db();
    let me = Identity {
        ids: vec!["U0ME".into()],
        name: None,
        avatar_url: None,
    };
    db.record_identity("slack", "slack", &me).unwrap();
    let mut message = make_message("a", "slack", "slack", "hi", 1_700_000_500);
    message.connector = "slack".into();
    message.sender = "U0AAA".into();
    message.sender_name = Some("Alice".into());
    db.upsert_message(&message).unwrap();

    let members = data(sb, &["members", "slack"]);
    let mut keys: Vec<&String> = members[0].as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(keys, ["avatar_url", "handle", "id", "is_me", "name"]);
    let shown: Vec<Value> = members
        .as_array()
        .unwrap()
        .iter()
        .map(|m| json!([m["id"], m["name"], m["is_me"]]))
        .collect();
    assert_eq!(shown[0], json!(["U0ME", "Me", true]));
    assert_eq!(shown[1], json!(["U0AAA", "Alice", false]));
    // A name is one line and holds no markup.
    let name = members[2]["name"].as_str().unwrap();
    assert!(!name.contains(['\n', '<', '>']), "{name:?}");

    // The members sync kept are not asked again.
    seed(sb, "linkedin");
    let bob = Member {
        id: "ACoBOB".into(),
        name: Some("Bob".into()),
        ..Default::default()
    };
    db.remember_members("linkedin", "linkedin", &[bob]).unwrap();
    assert_eq!(data(sb, &["members", "linkedin"])[0]["name"], "Bob");

    seed(sb, "gmail");
    assert!(refused(sb, None, &["members", "gmail"]).contains("not for gmail"));
    assert!(refused(sb, None, &["members", "nope"]).contains("not found"));
    hook(sb, "whatsapp", &["--allow-connection", "whatsapp"]);
    let error = refused(sb, Some("whatsapp"), &["members", "slack"]);
    assert!(error.contains("may only use the connections"), "{error}");
    daemon.stop().await;
}
