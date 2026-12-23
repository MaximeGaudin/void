//! `void react` end to end, through a sync daemon played by this test: the
//! real endpoint, with connectors that record what they are asked and reach no
//! service.

mod common;

use std::sync::{Arc, Mutex};

use common::SeededStore;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use void_core::connector::Connector;
use void_core::hooks::ActionOutcome as Outcome;
use void_core::models::{ConnectorType, ConversationKind, HealthStatus};
use void_core::reactions::{ReactionChange, ReactionRequest};
use void_core::test_fixtures::{make_conversation, make_message};

const SERVICES: [&str; 3] = ["slack", "whatsapp", "telegram"];

type Requests = Arc<Mutex<Vec<ReactionRequest>>>;

/// Answers like the connector of `kind` once its service accepted.
struct Stub {
    kind: &'static str,
    requests: Requests,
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
    async fn react(&self, request: &ReactionRequest) -> anyhow::Result<Option<ReactionChange>> {
        self.requests.lock().unwrap().push(request.clone());
        let emoji = request.emoji.clone().unwrap_or_default();
        Ok(Some(match self.kind {
            "slack" => ReactionChange::Named {
                name: void_core::emoji::to_name(&emoji)?,
                user: "UME".into(),
                is_from_me: Some(true),
                added: !request.remove,
                changed: true,
            },
            "whatsapp" => ReactionChange::Single {
                sender: "me@lid".into(),
                aliases: vec![],
                sender_name: None,
                is_from_me: true,
                emoji: request.emoji.clone().filter(|_| !request.remove),
            },
            _ if request.remove => ReactionChange::All { reactions: vec![] },
            _ => ReactionChange::All {
                reactions: vec![
                    json!({"emoji": emoji, "count": 1, "users": [], "is_from_me": true}),
                ],
            },
        }))
    }
}

struct Daemon {
    sb: SeededStore,
    requests: Requests,
    cancel: CancellationToken,
    server: tokio::task::JoinHandle<()>,
    _lock: void_core::sync::FileLock,
}

impl Daemon {
    async fn start() -> Self {
        let sb = SeededStore::new();
        let store = sb.dir().join("store");
        let requests = Requests::default();
        let server = void_whatsapp::rpc::Server::new(&store);
        for kind in SERVICES {
            sb.append_config(&format!(
                "[[connections]]\nid = \"{kind}\"\ntype = \"{kind}\"\n"
            ));
            let requests = Arc::clone(&requests);
            server
                .register_connector(kind, Arc::new(Stub { kind, requests }))
                .await;
            for (chat, conversation_kind) in [
                ("dm", ConversationKind::Dm),
                ("group", ConversationKind::Group),
            ] {
                add_message(&sb, kind, chat, conversation_kind);
            }
        }
        let cancel = CancellationToken::new();
        let listening = server.listening();
        let stop = cancel.clone();
        let server = tokio::spawn(async move { server.run(stop).await.unwrap() });
        listening.await;
        let lock = store.join(void_core::sync::LOCK_FILE);
        Self {
            sb,
            requests,
            cancel,
            server,
            _lock: void_core::sync::FileLock::acquire(&lock).unwrap(),
        }
    }

    async fn stop(self) {
        self.cancel.cancel();
        self.server.await.unwrap();
    }

    fn void(&self, line: &str) -> std::process::Output {
        run(&self.sb, line)
    }

    /// The reactions `void messages` shows for the message of `<kind>-<chat>`.
    fn shown(&self, conversation: &str) -> Value {
        let out = self.void(&format!("messages {conversation}"));
        let envelope: Value = serde_json::from_slice(&out.stdout).unwrap();
        envelope["data"][0]["metadata"]["reactions"].clone()
    }
}

fn run(sb: &SeededStore, line: &str) -> std::process::Output {
    sb.cmd()
        .env_remove("VOID_MCP")
        .args(line.split(' '))
        .output()
        .unwrap()
}

fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Conversation `<kind>-<chat>` with one message, `<kind>-<chat>-m`.
fn add_message(sb: &SeededStore, kind: &str, chat: &str, conversation_kind: ConversationKind) {
    let db = sb.db();
    let id = format!("{kind}-{chat}");
    let mut conversation = make_conversation(&id, kind, &format!("EXT-{id}"));
    conversation.connector = kind.into();
    conversation.kind = conversation_kind;
    db.upsert_conversation(&conversation).unwrap();
    let mut message = make_message(&format!("{id}-m"), &id, kind, "hello", 1_700_000_300);
    message.connector = kind.into();
    message.external_id = format!("ext-{id}");
    message.sender = "bob".into();
    db.upsert_message(&message).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn react_adds_and_removes_on_every_service_and_messages_shows_it() {
    let daemon = Daemon::start().await;
    for kind in SERVICES {
        for chat in ["dm", "group"] {
            let conversation = format!("{kind}-{chat}");
            let out = daemon.void(&format!("react {conversation}-m --emoji 👍"));
            assert!(out.status.success(), "{conversation}: {out:?}");
            let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(
                answer["data"],
                json!({"message_id": format!("{conversation}-m"), "emoji": "👍", "removed": false})
            );
            let shown = daemon.shown(&conversation);
            assert_eq!(shown[0]["is_from_me"], true, "{conversation}: {shown}");

            let emoji = if kind == "slack" {
                " --emoji thumbsup"
            } else {
                ""
            };
            let out = daemon.void(&format!("react {conversation}-m --remove{emoji}"));
            assert!(out.status.success(), "{conversation}: {out:?}");
            assert_eq!(daemon.shown(&conversation), json!([]), "{conversation}");
        }
    }
    let requests = daemon.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 12);
    assert_eq!(
        requests[2],
        ReactionRequest {
            external_id: "ext-slack-group".into(),
            conversation_external_id: "EXT-slack-group".into(),
            sender: "bob".into(),
            is_from_me: false,
            emoji: Some("👍".into()),
            remove: false,
        }
    );
    assert!(requests[3].remove);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn slack_react_still_works_and_updates_the_store() {
    let daemon = Daemon::start().await;
    let out = daemon.void("slack react slack-dm-m --emoji eyes");
    assert!(out.status.success(), "{out:?}");
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        answer["data"],
        json!({"message_id": "slack-dm-m", "emoji": "eyes"})
    );
    assert_eq!(
        daemon.shown("slack-dm"),
        json!([{"name": "eyes", "count": 1, "users": ["UME"], "is_from_me": true}])
    );

    let out = daemon.void("slack react whatsapp-dm-m --emoji eyes");
    assert!(stderr(&out).contains("not slack"), "{out:?}");
    let out = daemon.void("slack react slack-dm-m --emoji eyes --connection whatsapp");
    assert!(stderr(&out).contains("No Slack connection"), "{out:?}");
    assert_eq!(daemon.requests.lock().unwrap().len(), 1);
    daemon.stop().await;
}

#[test]
fn services_without_reactions_are_errors() {
    let sb = SeededStore::new();
    for (kind, name) in [
        ("imessage", "iMessage"),
        ("gmail", "Gmail"),
        ("linkedin", "LinkedIn"),
        ("hackernews", "Hacker News"),
    ] {
        sb.append_config(&format!(
            "[[connections]]\nid = \"{kind}\"\ntype = \"{kind}\"\n"
        ));
        add_message(&sb, kind, "dm", ConversationKind::Dm);
        for flags in ["--emoji 👍", "--remove"] {
            let out = run(&sb, &format!("react {kind}-dm-m {flags}"));
            assert_eq!(out.status.code(), Some(1), "{out:?}");
            let error = stderr(&out);
            assert!(
                error.contains(&format!("{name} cannot send reactions")),
                "{error}"
            );
        }
    }
    // Neither --emoji nor --remove, and an unknown message.
    assert!(stderr(&run(&sb, "react m1")).contains("--emoji"));
    assert_eq!(run(&sb, "react nope --remove").status.code(), Some(1));
}

/// Without a daemon the connector is used directly: what it refuses before
/// reaching its service comes back as an error, and nothing is stored.
#[test]
fn a_refused_reaction_is_not_stored() {
    let sb = SeededStore::new();
    sb.append_config(
        "[[connections]]\nid = \"slack\"\ntype = \"slack\"\nuser_token = \"xoxp-1\"\napp_token = \"xapp-1\"\n",
    );
    add_message(&sb, "slack", "dm", ConversationKind::Dm);
    let out = run(&sb, "react slack-dm-m --remove");
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("--emoji"), "{out:?}");
    let message = sb.db().get_message("slack-dm-m").unwrap().unwrap();
    assert!(message.metadata.is_none());
}

fn agent(daemon: &Daemon, line: &str) -> String {
    let out = daemon
        .sb
        .cmd()
        .env("VOID_HOOK", "ack")
        .env("VOID_HOOK_RUN", "r1")
        .args(line.split(' '))
        .output()
        .unwrap();
    if out.status.success() {
        String::new()
    } else {
        stderr(&out)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hook_reacts_within_its_permissions() {
    let daemon = Daemon::start().await;
    daemon
        .sb
        .cmd()
        .args(["hook", "create", "--name", "ack", "--prompt", "p"])
        .args(["--trigger", "new_message", "--max-actions", "2"])
        .args(["--allow-command", "react"])
        .args(["--allow-connection", "whatsapp"])
        .assert()
        .success();
    daemon
        .sb
        .db()
        .start_hook_run(&void_core::hooks::HookRunStart {
            run_id: "r1",
            hook_name: "ack",
            trigger_type: "new_message",
            started_at: 1,
            message_id: None,
            input_prompt: "p",
        })
        .unwrap();

    // Sending is not allowed, reacting is: it is not a send.
    let error = agent(&daemon, "reply whatsapp-dm-m --message hi");
    assert!(error.contains("lacks the permission"), "{error}");
    let error = agent(&daemon, "react telegram-dm-m --emoji 👍");
    assert!(error.contains("may only use the connections"), "{error}");
    assert_eq!(agent(&daemon, "react whatsapp-dm-m --emoji 👍"), "");
    assert_eq!(agent(&daemon, "react whatsapp-dm-m --remove"), "");
    let error = agent(&daemon, "react whatsapp-dm-m --emoji 👍");
    assert!(error.contains("2 change(s) per run"), "{error}");
    assert_eq!(daemon.requests.lock().unwrap().len(), 2);

    let rows = daemon.sb.db().hook_actions("r1").unwrap();
    let reactions: Vec<_> = rows
        .iter()
        .filter(|a| a.action == "react")
        .map(|a| (a.outcome, a.detail.as_deref(), a.connection_id.as_deref()))
        .collect();
    assert_eq!(reactions.len(), 4, "{rows:?}");
    assert_eq!(
        reactions[1..3],
        [
            (Outcome::Done, Some("👍"), Some("whatsapp")),
            (Outcome::Done, Some("remove"), Some("whatsapp")),
        ]
    );
    assert_eq!(reactions[0].0, Outcome::Refused);
    assert_eq!(reactions[3].0, Outcome::Refused);
    daemon.stop().await;
}
