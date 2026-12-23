//! `void edit` and `void delete` end to end, through a sync daemon played by
//! this test: the real endpoint, with connectors that record what they are
//! asked and reach no service.

mod common;

use std::sync::{Arc, Mutex};

use common::SeededStore;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use void_core::connector::Connector;
use void_core::models::{ConnectorType, ConversationKind, HealthStatus};
use void_core::own_messages::{DeleteRequest, EditRequest, EditedMessage};
use void_core::test_fixtures::{make_conversation, make_message};

const SERVICES: [&str; 3] = ["slack", "whatsapp", "telegram"];
const SENT: i64 = 1_700_000_300;

#[derive(Debug, Clone, PartialEq)]
enum Asked {
    Edit(EditRequest),
    Delete(DeleteRequest),
}

/// Accepts everything, or refuses everything with `refusal`.
#[derive(Clone)]
struct Stub {
    kind: &'static str,
    asked: Arc<Mutex<Vec<Asked>>>,
    refusal: Option<&'static str>,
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
    async fn edit(&self, request: &EditRequest) -> anyhow::Result<EditedMessage> {
        self.asked
            .lock()
            .unwrap()
            .push(Asked::Edit(request.clone()));
        if let Some(refusal) = self.refusal {
            anyhow::bail!(refusal);
        }
        Ok(match self.kind {
            // The form Slack keeps, and its time.
            "slack" => EditedMessage {
                body: Some(request.text.replace('&', "&amp;")),
                at: Some(SENT + 60),
            },
            _ => EditedMessage::default(),
        })
    }
    async fn delete(&self, request: &DeleteRequest) -> anyhow::Result<()> {
        self.asked
            .lock()
            .unwrap()
            .push(Asked::Delete(request.clone()));
        match self.refusal {
            Some(refusal) => anyhow::bail!(refusal),
            None => Ok(()),
        }
    }
}

struct Daemon {
    sb: SeededStore,
    asked: Arc<Mutex<Vec<Asked>>>,
    cancel: CancellationToken,
    server: tokio::task::JoinHandle<()>,
    _lock: void_core::sync::FileLock,
}

impl Daemon {
    async fn start(refusal: Option<&'static str>) -> Self {
        let sb = SeededStore::new();
        let store = sb.dir().join("store");
        let asked = Arc::default();
        let server = void_whatsapp::rpc::Server::new(&store);
        for kind in SERVICES {
            add_connection(&sb, kind);
            let stub = Stub {
                kind,
                asked: Arc::clone(&asked),
                refusal,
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
            asked,
            cancel,
            server,
            _lock: void_core::sync::FileLock::acquire(&lock).unwrap(),
        }
    }

    async fn stop(self) {
        self.cancel.cancel();
        self.server.await.unwrap();
    }

    /// The `data` of a command that succeeds.
    fn done(&self, args: &[&str]) -> Value {
        let out = run(&self.sb, None, args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        let envelope: Value = serde_json::from_slice(&out.stdout).unwrap();
        envelope["data"].clone()
    }

    /// What `void messages` shows of the user's message.
    fn shown(&self, kind: &str) -> Value {
        let messages = self.done(&["messages", kind]);
        let id = format!("{kind}-mine");
        let mut all = messages.as_array().unwrap().iter();
        all.find(|m| m["id"] == id.as_str()).unwrap().clone()
    }

    fn asked(&self) -> Vec<Asked> {
        self.asked.lock().unwrap().clone()
    }
}

fn run(sb: &SeededStore, hook: Option<&str>, args: &[&str]) -> std::process::Output {
    let mut cmd = sb.cmd();
    cmd.env_remove("VOID_MCP").args(args);
    if let Some(hook) = hook {
        cmd.env("VOID_HOOK", hook).env("VOID_HOOK_RUN", "r1");
    }
    cmd.output().unwrap()
}

/// The error of a command that fails.
fn refused(sb: &SeededStore, hook: Option<&str>, args: &[&str]) -> String {
    let out = run(sb, hook, args);
    assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Connection and conversation `kind`, with a message of the user,
/// `<kind>-mine`, and one void does not know the author of, `<kind>-other`.
fn add_connection(sb: &SeededStore, kind: &str) {
    sb.append_config(&format!(
        "[[connections]]\nid = \"{kind}\"\ntype = \"{kind}\"\n"
    ));
    let db = sb.db();
    let mut conversation = make_conversation(kind, kind, &format!("EXT-{kind}"));
    conversation.connector = kind.into();
    conversation.kind = ConversationKind::Dm;
    db.upsert_conversation(&conversation).unwrap();
    for who in ["mine", "other"] {
        let id = format!("{kind}-{who}");
        let mut message = make_message(&id, kind, kind, "helo", SENT);
        message.connector = kind.into();
        message.external_id = format!("ext-{id}");
        if who == "mine" {
            message.metadata = Some(json!({ "is_from_me": true }));
        }
        db.upsert_message(&message).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn edits_and_deletions_reach_the_service_and_show_in_messages() {
    let daemon = Daemon::start(None).await;
    for kind in SERVICES {
        let id = format!("{kind}-mine");
        let answer = daemon.done(&["edit", &id, "--message", "hello & co"]);
        assert_eq!(answer, json!({"message_id": id, "edited": true}));
        let shown = daemon.shown(kind);
        if kind == "slack" {
            assert_eq!(shown["body"], "hello &amp; co");
        } else {
            assert_eq!(shown["body"], "hello & co", "{kind}");
        }
        assert!(!shown["edited_at"].is_null(), "{shown}");

        let answer = daemon.done(&["delete", &id]);
        assert_eq!(
            answer,
            json!({"message_id": id, "deleted": true, "for_me": false})
        );
        let shown = daemon.shown(kind);
        assert!(shown["body"].is_null(), "{shown}");
        assert!(!shown["deleted_at"].is_null(), "{shown}");

        // Nothing is left to change.
        for args in [&["edit", &id, "--message", "x"][..], &["delete", &id]] {
            let error = refused(&daemon.sb, None, args);
            assert!(error.contains("was deleted"), "{error}");
        }
    }
    let asked = daemon.asked();
    assert_eq!(asked.len(), 6);
    assert_eq!(
        asked[0],
        Asked::Edit(EditRequest {
            external_id: "ext-slack-mine".into(),
            conversation_external_id: "EXT-slack".into(),
            sent_at: SENT,
            media_type: None,
            text: "hello & co".into(),
        })
    );
    assert_eq!(
        asked[1],
        Asked::Delete(DeleteRequest {
            external_id: "ext-slack-mine".into(),
            conversation_external_id: "EXT-slack".into(),
            sent_at: SENT,
            for_me: false,
        })
    );
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn for_me_is_passed_on() {
    let daemon = Daemon::start(None).await;
    let answer = daemon.done(&["delete", "telegram-mine", "--for-me"]);
    assert_eq!(answer["for_me"], true);
    let asked = daemon.asked();
    assert!(
        matches!(&asked[..], [Asked::Delete(d)] if d.for_me),
        "{asked:?}"
    );
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failure_leaves_the_stored_message_unchanged() {
    let daemon = Daemon::start(Some("too late to change this message")).await;
    for kind in SERVICES {
        let before = daemon.shown(kind);
        let id = format!("{kind}-mine");
        for args in [&["edit", &id, "--message", "x"][..], &["delete", &id]] {
            let error = refused(&daemon.sb, None, args);
            assert!(error.contains("too late to change this message"), "{error}");
        }
        assert_eq!(daemon.shown(kind), before);
    }
    assert_eq!(daemon.asked().len(), 6);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_messages_known_to_be_the_users_are_changed() {
    let daemon = Daemon::start(None).await;
    for kind in SERVICES {
        let id = format!("{kind}-other");
        for args in [&["edit", &id, "--message", "x"][..], &["delete", &id]] {
            let error = refused(&daemon.sb, None, args);
            assert!(error.contains("messages you sent"), "{error}");
        }
    }
    let former = ["slack", "edit", "slack-other", "--message", "x"];
    assert!(refused(&daemon.sb, None, &former).contains("messages you sent"));
    let empty = ["edit", "slack-mine", "--message", " "];
    assert!(refused(&daemon.sb, None, &empty).contains("empty"));
    assert_eq!(daemon.asked(), []);
    daemon.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn slack_edit_is_the_former_spelling() {
    let daemon = Daemon::start(None).await;
    let answer = daemon.done(&["slack", "edit", "slack-mine", "--message", "hello"]);
    assert_eq!(
        answer,
        json!({"message_id": "slack-mine", "ts": "ext-slack-mine"})
    );
    assert_eq!(daemon.shown("slack")["body"], "hello");
    let other = ["slack", "edit", "whatsapp-mine", "--message", "x"];
    assert!(refused(&daemon.sb, None, &other).contains("not slack"));
    daemon.stop().await;
}

#[test]
fn services_that_do_not_allow_it_are_errors() {
    let sb = SeededStore::new();
    for (kind, name) in [
        ("imessage", "iMessage"),
        ("gmail", "Gmail"),
        ("linkedin", "LinkedIn"),
        ("hackernews", "Hacker News"),
    ] {
        add_connection(&sb, kind);
        let id = format!("{kind}-mine");
        let edit = refused(&sb, None, &["edit", &id, "--message", "x"]);
        assert!(edit.contains(&format!("cannot edit {name} messages")));
        let delete = refused(&sb, None, &["delete", &id]);
        assert!(delete.contains(&format!("cannot delete {name} messages")));
    }
    refused(&sb, None, &["delete", "nope"]);
}

fn hook(sb: &SeededStore, name: &str, permissions: &[&str]) {
    sb.cmd()
        .args(["hook", "create", "--name", name, "--prompt", "p"])
        .args(["--trigger", "new_message"])
        .args(permissions)
        .assert()
        .success();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hook_edits_as_it_sends_and_deletes_with_its_own_permission() {
    let daemon = Daemon::start(None).await;
    let sb = &daemon.sb;
    let edit = |id| ["edit", id, "--message", "x"];

    // A hook without permissions, and one that may only write to a chat.
    hook(sb, "plain", &["--allow-command", "delete"]);
    let send = ["--allow-send", "--allow-recipient", "EXT-whatsapp"];
    hook(sb, "sender", &send);
    for args in [&edit("whatsapp-mine")[..], &["delete", "whatsapp-mine"]] {
        let error = refused(sb, Some("plain"), args);
        assert!(
            error.contains("lacks the permission") || error.contains("allow_delete"),
            "{error}"
        );
    }
    let error = refused(sb, Some("sender"), &edit("telegram-mine"));
    assert!(error.contains("allowed_recipients"), "{error}");
    let error = refused(sb, Some("sender"), &["delete", "whatsapp-mine"]);
    assert!(error.contains("allow_delete"), "{error}");
    assert_eq!(daemon.asked(), []);
    let out = run(sb, Some("sender"), &edit("whatsapp-mine"));
    assert!(out.status.success(), "{out:?}");

    // Deleting: within its connections, and not a permission to write.
    let delete = ["--allow-delete", "--allow-connection", "whatsapp"];
    hook(sb, "cleaner", &delete);
    let error = refused(sb, Some("cleaner"), &["delete", "telegram-mine"]);
    assert!(error.contains("may only use the connections"), "{error}");
    let error = refused(sb, Some("cleaner"), &edit("whatsapp-mine"));
    assert!(
        error.contains("disabled for agents started by a hook"),
        "{error}"
    );
    let out = run(sb, Some("cleaner"), &["delete", "whatsapp-mine"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(daemon.asked().len(), 2);
    daemon.stop().await;
}

/// Without a daemon the connector is used directly: what it refuses before
/// reaching its service comes back as an error, and nothing is stored.
#[test]
fn whatsapp_says_that_it_is_too_late() {
    let sb = SeededStore::new();
    add_connection(&sb, "whatsapp");
    let edit = refused(&sb, None, &["edit", "whatsapp-mine", "--message", "x"]);
    assert!(edit.contains("15 minutes"), "{edit}");
    let delete = refused(&sb, None, &["delete", "whatsapp-mine"]);
    assert!(delete.contains("2 days and 12 hours"), "{delete}");
    let for_me = refused(&sb, None, &["delete", "whatsapp-mine", "--for-me"]);
    assert!(for_me.contains("--for-me"), "{for_me}");
    let stored = sb.db().get_message("whatsapp-mine").unwrap().unwrap();
    assert_eq!(stored.body.as_deref(), Some("helo"));
    assert!(!stored.is_deleted());
}
