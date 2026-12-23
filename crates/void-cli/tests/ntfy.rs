//! `void send --via ntfy` against a mock server: default topic, options, the
//! agent allow-list and what the errors and logs show.

use serde_json::{json, Value};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOPIC: &str = "alerts-0123456789abcdef";
const TOKEN: &str = "tk_0123456789abcdef";

struct Env {
    dir: tempfile::TempDir,
    server: MockServer,
}

impl Env {
    async fn new(config: &str) -> Self {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "n1"})))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        std::fs::create_dir_all(&store).unwrap();
        let config = format!(
            "[store]\npath = {:?}\n\n{config}\n[[connections]]\nid = \"alerts\"\ntype = \"ntfy\"\n\
             server = \"{}\"\ntopic = \"{TOPIC}\"\ntoken = \"{TOKEN}\"\ndefault_priority = \"high\"\n",
            store.to_string_lossy(),
            server.uri()
        );
        std::fs::write(dir.path().join("config.toml"), config).unwrap();
        let env = Self { dir, server };
        env.set_permissions("");
        env
    }

    /// The hook `triage`, with these `[permissions]`.
    fn set_permissions(&self, toml: &str) {
        use void_core::hooks::{create_hook, Hook, Trigger};
        let mut hook = Hook::new("triage", Trigger::new_message(None), "p");
        hook.permissions = toml::from_str(toml).unwrap();
        create_hook(&self.dir.path().join("hooks"), &hook, true).unwrap();
    }

    fn void(&self, hook: bool, args: &[&str]) -> std::process::Output {
        let mut cmd = assert_cmd::Command::cargo_bin("void").unwrap();
        cmd.env_remove("VOID_HOOK").env_remove("VOID_MCP");
        if hook {
            cmd.env("VOID_HOOK", "triage");
        }
        cmd.arg("--config").arg(self.dir.path().join("config.toml"));
        cmd.args(args).output().unwrap()
    }

    fn send(&self, hook: bool, args: &[&str]) -> (bool, String) {
        let args = [&["-v", "send", "--via", "ntfy", "--message", "hi"], args].concat();
        let out = self.void(hook, &args);
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    async fn published(&self) -> Vec<Value> {
        let requests = self.server.received_requests().await.unwrap();
        requests.iter().map(|r| r.body_json().unwrap()).collect()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn send_uses_the_connection_topic_and_never_shows_it() {
    let env = Env::new("").await;
    let (ok, stderr) = env.send(false, &[]);
    assert!(ok, "{stderr}");
    let (ok, other) = env.send(
        false,
        &[
            "--to",
            "other-topic-0123456789",
            "--subject",
            "Incident",
            "--priority",
            "urgent",
            "--tags",
            "rotating_light,db",
            "--click",
            "https://example.com/1",
        ],
    );
    assert!(ok, "{other}");
    assert_eq!(
        env.published().await,
        [
            json!({"topic": TOPIC, "message": "hi", "priority": 4}),
            json!({
                "topic": "other-topic-0123456789", "message": "hi", "title": "Incident",
                "priority": 5, "tags": ["rotating_light", "db"], "click": "https://example.com/1",
            }),
        ]
    );
    for shown in [stderr, other] {
        assert!(!shown.contains("0123456789"), "{shown}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn delayed_send_reports_the_delivery_time() {
    let env = Env::new("").await;
    let at = chrono::Utc::now().timestamp() + 3600;
    let at = at.to_string();
    let args = ["send", "--via", "ntfy", "--message", "hi", "--at", &at];
    let out = env.void(false, &args);
    let stdout: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(stdout["data"]["status"], "scheduled", "{stdout}");
    assert_eq!(env.published().await[0]["delay"], json!(at));
}

#[tokio::test(flavor = "multi_thread")]
async fn options_ntfy_does_not_have_are_refused() {
    let env = Env::new("").await;
    for option in [
        &["--file", "a.pdf"][..],
        &["--cc", "a@example.com"],
        &["--bcc", "a@example.com"],
        &["--signature"],
        &["--conversation", "c1"],
    ] {
        let (ok, stderr) = env.send(false, option);
        assert!(!ok && stderr.contains("not supported for ntfy"), "{stderr}");
        assert!(stderr.contains(option[0]), "{stderr}");
    }
    assert!(env.published().await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn hook_agents_reach_only_the_allowed_topic() {
    let env = Env::new("").await;
    let (ok, stderr) = env.send(true, &[]);
    assert!(!ok && stderr.contains("disabled for agents"), "{stderr}");

    // The connection's own topic is not on the list: leaving --to out does
    // not get around it.
    let config = "[hooks]\nallow_send = true\nallowed_recipients = [\"other\"]\n";
    let env = Env::new(config).await;
    let (ok, stderr) = env.send(true, &[]);
    assert!(!ok && stderr.contains("allowed_recipients"), "{stderr}");
    assert!(!stderr.contains(TOPIC), "{stderr}");
    assert!(env.published().await.is_empty());

    let config = format!("[hooks]\nallow_send = true\nallowed_recipients = [\"{TOPIC}\"]\n");
    let env = Env::new(&config).await;
    let list = format!("{TOPIC},{TOPIC}");
    for to in ["other", &TOPIC.to_uppercase(), &list, ""] {
        let (ok, stderr) = env.send(true, &["--to", to]);
        assert!(!ok, "{to}: {stderr}");
    }
    assert!(env.published().await.is_empty());
    let (ok, stderr) = env.send(true, &[]);
    assert!(ok, "{stderr}");
    assert_eq!(env.published().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn ntfy_options_are_refused_for_other_connectors() {
    let env = Env::new("").await;
    for option in [
        ["--priority", "high"],
        ["--click", "https://example.com"],
        ["--tags", "x"],
    ] {
        let send = ["send", "--via", "slack", "--to", "C1", "--message", "hi"];
        let out = env.void(false, &[&send[..], &option[..]].concat());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success());
        assert!(stderr.contains("only supported for ntfy"), "{stderr}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn config_get_redacts_the_topic() {
    let env = Env::new("").await;
    let out = env.void(false, &["config", "get", "alerts"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("default_priority"), "{stdout}");
    assert!(!stdout.contains("0123456789"), "{stdout}");
}

/// The hook's own list is enough, and its topic is not printed.
#[tokio::test(flavor = "multi_thread")]
async fn a_hook_may_be_allowed_its_topic_alone() {
    let env = Env::new("").await;
    env.set_permissions(&format!(
        "allow_send = true\nallowed_recipients = [\"{TOPIC}\"]"
    ));
    let (ok, stderr) = env.send(true, &["--to", "other"]);
    assert!(!ok && stderr.contains("hook 'triage'"), "{stderr}");
    let (ok, stderr) = env.send(true, &[]);
    assert!(ok, "{stderr}");
    assert_eq!(env.published().await.len(), 1);
    for args in [&["hook", "show", "triage"][..], &["hook", "list"]] {
        let out = env.void(true, args);
        assert!(out.status.success(), "{out:?}");
        assert!(!String::from_utf8_lossy(&out.stdout).contains(TOPIC));
    }
}
