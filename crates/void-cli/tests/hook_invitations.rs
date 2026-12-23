//! A hook that answers LinkedIn invitations (`answer_invitations`), against a
//! mock of Unipile: nothing here reaches LinkedIn.

mod common;

use common::SeededStore;
use predicates::prelude::*;
use serde_json::{json, Value};
use void_core::hooks::{ActionOutcome as Outcome, HookRunStart};
use void_core::test_fixtures::{make_conversation, make_message};
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A store with the pending invitations 1, 2 and 3, answered at `server`.
fn store(server: &MockServer) -> SeededStore {
    let sb = SeededStore::new();
    sb.append_config(&format!(
        "[[connections]]\nid = \"li\"\ntype = \"linkedin\"\napi_key = \"key\"\n\
         dsn = \"{}\"\naccount_id = \"acc\"\n",
        server.uri()
    ));
    let db = sb.db();
    for n in ["1", "2", "3"] {
        let id = format!("li-invitation-{n}");
        let external_id = format!("linkedin_li_invitation_{n}");
        let mut conv = make_conversation(&id, "li", &external_id);
        conv.connector = "linkedin".into();
        conv.metadata = Some(json!({"source": "linkedin_invitation", "pending": true,
            "invitation_id": n, "member_id": format!("ACo{n}")}));
        db.upsert_conversation(&conv).unwrap();
        let mut message = make_message(&format!("{id}-message"), &id, "li", "Hi!", 1_700_000_000);
        message.connector = "linkedin".into();
        message.external_id = format!("{external_id}_message");
        db.upsert_message(&message).unwrap();
        db.set_sync_state("li", &format!("linkedin_invitation_secret_{n}"), "s3cret")
            .unwrap();
    }
    sb
}

async fn unipile() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&server)
        .await;
    server
}

async fn answers(server: &MockServer) -> Vec<(String, String)> {
    let requests = server.received_requests().await.unwrap();
    let answer = |r: &wiremock::Request| {
        let body: Value = serde_json::from_slice(&r.body).unwrap();
        let id = r.url.path().rsplit('/').next().unwrap().to_string();
        (id, body["action"].as_str().unwrap().to_string())
    };
    requests.iter().map(answer).collect()
}

fn create(sb: &SeededStore, trigger: &[&str], permissions: &[&str]) {
    sb.cmd()
        .args(["hook", "create", "--name", "sort", "--prompt", "p"])
        .args(trigger)
        .args(permissions)
        .assert()
        .success();
}

const ON_INVITATION: &[&str] = &[
    "--trigger",
    "new_message",
    "--conversation",
    "linkedin_*_invitation_*",
];
const DAILY: &[&str] = &["--trigger", "schedule", "--cron", "0 8 * * *"];

fn start_run(sb: &SeededStore, trigger_type: &str, message_id: Option<&str>) {
    let run = HookRunStart {
        run_id: "r1",
        hook_name: "sort",
        trigger_type,
        started_at: 1,
        message_id,
        input_prompt: "p",
    };
    sb.db().start_hook_run(&run).unwrap();
}

/// `void <line>` as the agent of the run `r1`; its error, empty for a success.
fn agent(sb: &SeededStore, line: &str) -> String {
    let out = sb
        .cmd()
        .env("VOID_HOOK", "sort")
        .env("VOID_HOOK_RUN", "r1")
        .args(line.split(' '))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.success(), stderr.is_empty(), "{line}: {stderr}");
    stderr
}

fn journal(sb: &SeededStore) -> Vec<(String, Outcome)> {
    let rows = sb.db().hook_actions("r1").unwrap();
    rows.into_iter().map(|a| (a.action, a.outcome)).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_invitation_that_started_the_run_is_answered() {
    let server = unipile().await;
    let sb = store(&server);
    create(&sb, ON_INVITATION, &["--allow-invitation-answer", "accept"]);
    start_run(&sb, "new_message", Some("li-invitation-1-message"));

    let other = agent(&sb, "linkedin invitations accept 2");
    assert!(other.contains("started its run"), "{other}");
    let ignore = agent(&sb, "linkedin invitations ignore 1");
    assert!(ignore.contains("answer_invitations"), "{ignore}");
    for line in [
        "send --via linkedin --to ACo1 --message hi",
        "reply li-invitation-1-message --message hi",
        "forward li-invitation-1-message --to a@example.com",
    ] {
        let error = agent(&sb, line);
        assert!(error.contains("disabled for agents"), "{line}: {error}");
    }
    assert_eq!(answers(&server).await, []);

    assert_eq!(
        agent(&sb, "linkedin invitations accept li-invitation-1-message"),
        ""
    );
    assert_eq!(answers(&server).await, [("1".into(), "accept".into())]);
    let expected = [
        ("invitation_accept", Outcome::Refused),
        ("invitation_ignore", Outcome::Refused),
        ("send", Outcome::Refused),
        ("reply", Outcome::Refused),
        ("forward", Outcome::Refused),
        ("invitation_accept", Outcome::Done),
    ];
    assert_eq!(journal(&sb), expected.map(|(a, o)| (a.to_string(), o)));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_that_waits_is_done_and_says_why() {
    let server = MockServer::start().await;
    for (n, status) in [(1, 503), (2, 422)] {
        Mock::given(path(format!("/api/v1/users/invite/received/{n}")))
            .respond_with(ResponseTemplate::new(status))
            .mount(&server)
            .await;
    }
    let sb = store(&server);
    let accept = ["--allow-invitation-answer", "accept", "--max-actions", "5"];
    create(&sb, DAILY, &accept);
    start_run(&sb, "schedule", None);

    let refused = agent(&sb, "linkedin invitations accept 2");
    assert!(refused.contains("422"), "{refused}");
    assert_eq!(agent(&sb, "linkedin invitations accept 1"), "");
    let rows = sb.db().hook_actions("r1").unwrap();
    assert_eq!(rows[0].outcome, Outcome::Failed);
    assert_eq!(rows[1].outcome, Outcome::Done);
    let why = rows[1].error.as_deref().unwrap();
    assert!(why.contains("`void sync` makes the change later"), "{why}");
}

#[tokio::test(flavor = "multi_thread")]
async fn ignoring_can_be_allowed_and_config_forbids_everything() {
    let server = unipile().await;
    let sb = store(&server);
    create(&sb, ON_INVITATION, &["--allow-invitation-answer", "ignore"]);
    start_run(&sb, "new_message", Some("li-invitation-1-message"));
    assert_eq!(agent(&sb, "linkedin invitations ignore 1"), "");
    assert_eq!(answers(&server).await, [("1".into(), "decline".into())]);
    assert_eq!(
        journal(&sb),
        [("invitation_ignore".to_string(), Outcome::Done)]
    );

    let sb = store(&server);
    create(&sb, ON_INVITATION, &["--allow-invitation-answer", "ignore"]);
    start_run(&sb, "new_message", Some("li-invitation-1-message"));
    sb.append_config("[hooks]\nallow_send = false\n");
    let error = agent(&sb, "linkedin invitations ignore 1");
    assert!(error.contains("forbids it to every hook"), "{error}");
    assert_eq!(answers(&server).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_the_permission_or_an_invitation_nothing_is_answered() {
    let server = unipile().await;
    let sb = store(&server);
    create(&sb, ON_INVITATION, &[]);
    start_run(&sb, "new_message", Some("li-invitation-1-message"));
    let error = agent(&sb, "linkedin invitations accept 1");
    assert!(error.contains("disabled for agents"), "{error}");

    // Started by an ordinary message.
    let sb = store(&server);
    let any = ["--trigger", "new_message"];
    create(&sb, &any, &["--allow-invitation-answer", "accept"]);
    start_run(&sb, "new_message", Some("m1"));
    let error = agent(&sb, "linkedin invitations accept 1");
    assert!(error.contains("by the message 'm1'"), "{error}");
    assert_eq!(answers(&server).await, []);
}

/// Refused attempts cost nothing and give nothing back; failed and repeated
/// ones count.
#[tokio::test(flavor = "multi_thread")]
async fn a_schedule_answers_up_to_max_actions() {
    let server = MockServer::start().await;
    Mock::given(path("/api/v1/users/invite/received/1"))
        .and(body_partial_json(json!({"action": "accept"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&server)
        .await;
    let sb = store(&server);
    let accept = ["--allow-invitation-answer", "accept"];
    sb.cmd()
        .args(["hook", "create", "--name", "sort", "--prompt", "p"])
        .args(DAILY)
        .args(accept)
        .assert()
        .failure()
        .stderr(predicate::str::contains("needs max_actions"));
    create(&sb, DAILY, &[&accept[..], &["--max-actions", "2"]].concat());
    start_run(&sb, "schedule", None);

    for _ in 0..3 {
        let error = agent(&sb, "linkedin invitations ignore 1");
        assert!(error.contains("answer_invitations"), "{error}");
    }
    assert_eq!(agent(&sb, "linkedin invitations accept 1"), "");
    let repeated = agent(&sb, "linkedin invitations accept 1");
    assert!(repeated.contains("No pending invitation"), "{repeated}");
    for n in [2, 3] {
        let error = agent(&sb, &format!("linkedin invitations accept {n}"));
        assert!(error.contains("2 change(s) per run"), "{error}");
    }
    assert_eq!(answers(&server).await, [("1".into(), "accept".into())]);
    let outcomes: Vec<_> = journal(&sb).into_iter().map(|(_, o)| o).collect();
    use Outcome::{Done, Failed, Refused};
    assert_eq!(
        outcomes,
        [Refused, Refused, Refused, Done, Failed, Refused, Refused]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_permission_is_created_shown_edited_and_cleared() {
    let sb = SeededStore::new();
    let both = ["accept", "ignore"].map(|a| ["--allow-invitation-answer", a]);
    create(&sb, ON_INVITATION, &both.concat());
    let read = |args: &[&str]| {
        let out = sb.cmd().args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["data"].take()
    };
    let expected = json!({"answer_invitations": ["accept", "ignore"]});
    assert_eq!(read(&["hook", "list"])[0]["permissions"], expected);
    let shown = read(&["hook", "show", "sort"]);
    assert_eq!(shown["permissions"], expected);
    let effective = &shown["effective_permissions"];
    assert_eq!(
        effective["answer_invitations"],
        expected["answer_invitations"]
    );
    assert_eq!(effective["allow_send"], false);

    sb.cmd()
        .args(["hook", "edit", "sort"])
        .args(["--allow-invitation-answer", "decline"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "unknown invitation answer 'decline': use accept or ignore",
        ));
    let edit = |args: &[&str]| {
        let edited = read(&[&["hook", "edit", "sort"], args].concat());
        edited["permissions"].clone()
    };
    assert_eq!(
        edit(&["--allow-invitation-answer", "ignore", "--max-actions", "1"]),
        json!({"answer_invitations": ["ignore"], "max_actions": 1})
    );
    assert_eq!(
        edit(&["--clear-permissions", "--max-actions", "1"]),
        json!({"max_actions": 1})
    );
}

/// The whole way: void starts the agent, which tries more than it may.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_real_run_answers_its_own_invitation_only() {
    use std::os::unix::fs::PermissionsExt;
    let server = unipile().await;
    let sb = store(&server);
    let program = sb.dir().join("agent.sh");
    let void = sb.shell_command();
    let script = format!(
        "#!/bin/sh\ncat > /dev/null\n\
         {void} linkedin invitations accept 2 > /dev/null 2>&1\n\
         {void} send --via linkedin --to ACo1 --message x > /dev/null 2>&1\n\
         {void} linkedin invitations accept 1 > /dev/null\n\
         {void} mcp <<'END' > /dev/null\n{}\n{}\n{}\nEND\n\
         echo '{{\"type\":\"result\",\"result\":\"sorted\",\"is_error\":false}}'\n",
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "t", "version": "1"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
            "name": "run", "arguments": {"args": ["linkedin", "invitations", "accept", "3"]}}}),
    );
    std::fs::write(&program, script).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let agent = ["--agent", program.to_str().unwrap()];
    let accept = ["--allow-invitation-answer", "accept"];
    create(&sb, ON_INVITATION, &[agent, accept].concat());
    sb.cmd()
        .args(["hook", "test", "sort"])
        .args(["--message-id", "li-invitation-1-message"])
        .assert()
        .success()
        .stdout("sorted\n");

    assert_eq!(answers(&server).await, [("1".into(), "accept".into())]);
    let out = sb
        .cmd()
        .args(["hook", "log", "--id", "1"])
        .output()
        .unwrap();
    let log: Value = serde_json::from_slice(&out.stdout).unwrap();
    let actions = log["data"]["actions"].as_array().unwrap().iter();
    let actions: Vec<_> = actions
        .map(|a| {
            (
                a["action"].as_str().unwrap(),
                a["outcome"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        actions,
        [
            ("invitation_accept", "refused"),
            ("send", "refused"),
            ("invitation_accept", "done"),
            ("invitation_accept", "refused"),
        ],
        "{log}"
    );
}
