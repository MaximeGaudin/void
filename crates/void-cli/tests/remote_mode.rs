//! Remote store mode end to end through the `void` binary (TC-04, CLI half).
//!
//! A fake `ssh` on `PATH` runs every remote command on this machine, and a
//! `void` symlink next to it plays the server's binary, so the client's
//! snapshot fetch, its proxying (with `--local-store` on the "server") and
//! its error paths run for real against a local "server" store.
#![cfg(unix)]

use std::path::PathBuf;

use assert_cmd::Command;
use tempfile::TempDir;
use void_core::db::Database;
use void_core::models::ConversationKind;
use void_core::test_fixtures::{make_conversation_named, make_message_with_sender};

struct Remote {
    dir: TempDir,
    bin: PathBuf,
    client_config: PathBuf,
    server_store: PathBuf,
}

impl Remote {
    /// `ssh_exit`: `None` runs commands, `Some(code)` fails every call.
    fn new(ssh_exit: Option<i32>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::os::unix::fs::symlink(assert_cmd::cargo::cargo_bin("void"), bin.join("void")).unwrap();
        let log = dir.path().join("ssh.log");
        let body = match ssh_exit {
            None => format!(
                "#!/bin/sh\nfor last; do :; done\nprintf '%s\\n' \"$last\" | tr '\\n' ' ' >> '{log}'; echo >> '{log}'\nexec sh -c \"$last\"\n",
                log = log.display()
            ),
            Some(code) => format!(
                "#!/bin/sh\necho 'ssh: connect to host h port 22: Connection refused' >&2\nexit {code}\n"
            ),
        };
        let ssh = bin.join("ssh");
        std::fs::write(&ssh, body).unwrap();
        std::fs::set_permissions(&ssh, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();

        // The "server": its config and store.
        let server_store = dir.path().join("server-store");
        let server_config = dir.path().join("server-config.toml");
        std::fs::write(
            &server_config,
            format!(
                "[store]\npath = \"{}\"\n\n[[connections]]\nid = \"test-slack\"\ntype = \"hackernews\"\n",
                server_store.display()
            ),
        )
        .unwrap();
        let db = Database::open(&server_store.join("void.db")).unwrap();
        db.upsert_conversation(&make_conversation_named(
            "c1",
            "C1",
            "general",
            ConversationKind::Channel,
        ))
        .unwrap();
        db.upsert_message(&make_message_with_sender(
            "m1",
            "c1",
            "alice@example.com",
            "PANGOLIN on the server",
            chrono::Utc::now().timestamp(),
        ))
        .unwrap();
        drop(db);

        let client_config = dir.path().join("client.toml");
        std::fs::write(
            &client_config,
            format!(
                "[store]\nmode = \"remote\"\n[store.remote]\nhost = \"h\"\n\
                 remote_config_path = \"{}\"\nremote_store_path = \"{}\"\n\
                 [store.remote.cache]\npath = \"{}\"\n",
                server_config.display(),
                server_store.display(),
                dir.path().join("cache").display()
            ),
        )
        .unwrap();
        Self {
            dir,
            bin,
            client_config,
            server_store,
        }
    }

    fn void(&self, args: &[&str]) -> std::process::Output {
        self.void_with_stdin(args, Vec::new())
    }

    fn void_with_stdin(&self, args: &[&str], stdin: Vec<u8>) -> std::process::Output {
        let path = format!(
            "{}:{}",
            self.bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        Command::cargo_bin("void")
            .unwrap()
            .env("PATH", path)
            .env("HOME", self.dir.path())
            .env_remove("VOID_HOOK")
            .env_remove("VOID_MCP")
            .arg("--config")
            .arg(&self.client_config)
            .args(args)
            .write_stdin(stdin)
            .timeout(std::time::Duration::from_secs(60))
            .output()
            .unwrap()
    }

    fn ssh_log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("ssh.log")).unwrap_or_default()
    }

    fn server_db(&self) -> Database {
        Database::open(&self.server_store.join("void.db")).unwrap()
    }
}

fn stdout(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn reads_use_a_snapshot_of_the_server_store() {
    let r = Remote::new(None);
    let out = r.void(&["inbox"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("PANGOLIN"), "{}", stdout(&out));
    assert!(r.dir.path().join("cache").join("void.db").exists());

    // Within the TTL the second read does not connect again.
    let calls = r.ssh_log().lines().count();
    let out = r.void(&["search", "PANGOLIN"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(r.ssh_log().lines().count(), calls, "{}", r.ssh_log());
    let out = r.void(&["message", "m1"]);
    assert!(stdout(&out).contains("PANGOLIN"), "{}", stderr(&out));
    assert_eq!(r.ssh_log().lines().count(), calls, "{}", r.ssh_log());
}

#[test]
fn writes_are_proxied_to_the_server_store() {
    let r = Remote::new(None);
    let out = r.void(&["archive", "m1"]);
    assert!(out.status.success(), "{}{}", stdout(&out), stderr(&out));
    assert!(
        r.server_db()
            .get_message("m1")
            .unwrap()
            .unwrap()
            .is_archived,
        "archived on the server"
    );
    let log = r.ssh_log();
    assert!(log.contains("--local-store"), "{log}");
    assert!(log.contains(&r.server_store.display().to_string()), "{log}");
    assert!(
        !log.contains(&r.client_config.display().to_string()),
        "client-only --config stripped: {log}"
    );

    let out = r.void(&["unarchive", "m1"]);
    assert!(out.status.success(), "{}{}", stdout(&out), stderr(&out));
    let restored = r.server_db().get_message("m1").unwrap().unwrap();
    assert!(!restored.is_archived, "unarchived on the server");

    // The remote exit code is relayed.
    let out = r.void(&["archive", "nope"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
}

#[test]
fn hook_guard_applies_before_proxying() {
    let r = Remote::new(None);
    let hook =
        void_core::hooks::Hook::new("triage", void_core::hooks::Trigger::new_message(None), "p");
    let hooks = void_core::hooks::hooks_dir_for(&r.client_config);
    void_core::hooks::create_hook(&hooks, &hook, false).unwrap();
    let path = format!(
        "{}:{}",
        r.bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = Command::cargo_bin("void")
        .unwrap()
        .env("PATH", path)
        .env("HOME", r.dir.path())
        .env("VOID_HOOK", "triage")
        .env_remove("VOID_MCP")
        .arg("--config")
        .arg(&r.client_config)
        .args(["send", "--via", "slack", "--to", "C1", "--message", "hi"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("disabled for agents started by a hook"),
        "{}",
        stderr(&out)
    );
    assert!(
        !r.ssh_log().contains(" send "),
        "never proxied: {}",
        r.ssh_log()
    );
}

#[test]
fn unreachable_host_is_reported() {
    let r = Remote::new(Some(255));
    let out = r.void(&["archive", "m1"]);
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(
        err.contains("Connection refused") || err.contains("255"),
        "{err}"
    );

    let out = r.void(&["inbox"]);
    assert!(
        !out.status.success(),
        "no snapshot and no host: {}",
        stdout(&out)
    );
}

/// The list comes from the snapshot, an answer goes through the server.
#[test]
fn linkedin_invitations_are_listed_here_and_answered_there() {
    let r = Remote::new(None);
    let mut conv = make_conversation_named(
        "li-invitation-7",
        "linkedin_li_invitation_7",
        "Bob Lee",
        ConversationKind::Dm,
    );
    conv.connector = "linkedin".into();
    conv.metadata = Some(serde_json::json!({
        "source": "linkedin_invitation", "pending": true, "invitation_id": "7"}));
    r.server_db().upsert_conversation(&conv).unwrap();

    let out = r.void(&["linkedin", "invitations", "list"]);
    assert!(stdout(&out).contains("Bob Lee"), "{}", stderr(&out));
    assert!(!r.ssh_log().contains("invitations"), "{}", r.ssh_log());

    // The server has no such connection: it is the one that says so.
    let out = r.void(&["linkedin", "invitations", "accept", "7"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("not found"), "{}", stderr(&out));
    assert!(r.ssh_log().contains("invitations"), "{}", r.ssh_log());
}

/// The HTML is read by the server, which holds the Gmail account.
#[test]
fn gmail_thread_html_is_read_by_the_server() {
    let r = Remote::new(None);
    let out = r.void(&["gmail", "thread", "t1", "--html"]);
    // The server has no Gmail connection: it is the one that says so.
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("No Gmail connection"),
        "{}",
        stderr(&out)
    );
    let log = r.ssh_log();
    assert!(log.contains("--html") && log.contains("thread"), "{log}");
}

/// The server holds the sessions: a sent message is changed, and stored, there.
#[test]
fn edit_and_delete_are_proxied_to_the_server() {
    let r = Remote::new(None);
    let mut message = r.server_db().get_message("m1").unwrap().unwrap();
    message.id = "im1".into();
    message.external_id = "im1".into();
    message.connector = "imessage".into();
    r.server_db().upsert_message(&message).unwrap();
    for (args, error) in [
        (
            &["edit", "im1", "--message", "new"][..],
            "cannot edit iMessage",
        ),
        (&["delete", "im1", "--for-me"], "cannot delete iMessage"),
    ] {
        let out = r.void(args);
        assert_eq!(out.status.code(), Some(1));
        assert!(stderr(&out).contains(error), "{}", stderr(&out));
    }
    let log = r.ssh_log();
    assert!(log.contains("edit") && log.contains("--for-me"), "{log}");
}

/// The server holds the sessions: a reaction is sent, and stored, there.
#[test]
fn react_is_proxied_to_the_server() {
    let r = Remote::new(None);
    let mut message = r.server_db().get_message("m1").unwrap().unwrap();
    message.id = "im1".into();
    message.external_id = "im1".into();
    message.connector = "imessage".into();
    r.server_db().upsert_message(&message).unwrap();
    let out = r.void(&["react", "im1", "--emoji", "👍"]);
    // The server is the one that says that this service cannot react.
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("iMessage cannot send reactions"),
        "{}",
        stderr(&out)
    );
    let log = r.ssh_log();
    assert!(log.contains("react") && log.contains("👍"), "{log}");
}

/// A read mark is made by the server too, and the local snapshot is not
/// changed.
#[test]
fn read_is_proxied_to_the_server() {
    let r = Remote::new(None);
    let mut message = r.server_db().get_message("m1").unwrap().unwrap();
    message.id = "im1".into();
    message.external_id = "im1".into();
    message.connector = "imessage".into();
    r.server_db().upsert_message(&message).unwrap();
    for (command, expected) in [("read", "as read"), ("unread", "as unread")] {
        let out = r.void(&[command, "im1"]);
        assert_eq!(out.status.code(), Some(1));
        let answer = String::from_utf8_lossy(&out.stdout);
        assert!(
            answer.contains("iMessage messages") && answer.contains(expected),
            "{answer}"
        );
    }
}

/// The server's store is followed live, over one connection that `ssh` holds
/// alone. Nothing is written, so `proxy_writes = false` does not matter.
#[test]
fn watch_follows_the_server_store() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    let r = Remote::new(None);
    let config = std::fs::read_to_string(&r.client_config).unwrap();
    std::fs::write(
        &r.client_config,
        config.replace("[store.remote]\n", "[store.remote]\nproxy_writes = false\n"),
    )
    .unwrap();
    let path = format!(
        "{}:{}",
        r.bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("void"))
        .env("PATH", path)
        .env("HOME", r.dir.path())
        .env_remove("VOID_HOOK")
        .arg("--config")
        .arg(&r.client_config)
        .args(["watch", "--full", "--type", "message.archived"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut next =
        || -> serde_json::Value { serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap() };
    assert_eq!(next()["type"], "ping");
    r.server_db().mark_message_archived("m1").unwrap();
    let line = next();
    assert_eq!(line["message_id"], "m1");
    assert_eq!(line["message"]["body"], "PANGOLIN on the server");
    let log = r.ssh_log();
    assert!(log.contains("exec void") && log.contains("watch"), "{log}");

    // The client leaves: the server's process ends by itself.
    drop(lines);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while child.try_wait().unwrap().is_none() {
        assert!(std::time::Instant::now() < deadline, "still running");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// `--file -`: the file goes through SSH to the server, which sends it and
/// keeps no copy. A file that is cut on the way is not sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_on_stdin_is_sent_by_the_server_without_a_copy_left() {
    use wiremock::{matchers, Mock, MockServer, ResponseTemplate};

    let api = MockServer::start().await;
    Mock::given(matchers::path("/api/v1/chats/chat-1/messages"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "id": "sent-1" })),
        )
        .expect(1)
        .mount(&api)
        .await;
    let r = Remote::new(None);
    let config = r.dir.path().join("server-config.toml");
    let linkedin = format!(
        "\n[[connections]]\nid = \"li\"\ntype = \"linkedin\"\napi_key = \"k\"\ndsn = \"{}\"\n\
         account_id = \"a\"\n",
        api.uri()
    );
    let toml = std::fs::read_to_string(&config).unwrap() + &linkedin;
    std::fs::write(&config, toml).unwrap();
    let left = || {
        let entries = ["outgoing", "staging"].map(|d| std::fs::read_dir(r.server_store.join(d)));
        let entries = entries.into_iter().flatten().flatten();
        let names = entries.map(|e| e.unwrap().file_name().into_string().unwrap());
        names.filter(|n| n != ".lock").collect::<Vec<_>>()
    };

    let send = "send --via linkedin --to linkedin_li_chat-1 --message hi --file - --file-name";
    let args: Vec<&str> = send.split(' ').chain(["it's a photo.bin"]).collect();
    let file: Vec<u8> = (0..500_000u32).map(|i| (i % 251) as u8).collect();
    let out = r.void_with_stdin(&args, file.clone());
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("sent-1"), "{}", stdout(&out));
    let body = api.received_requests().await.unwrap().remove(0).body;
    assert!(body.windows(file.len()).any(|w| w == file));
    assert!(String::from_utf8_lossy(&body).contains("it's a photo.bin"));
    assert!(r.server_store.join("outgoing").is_dir());
    assert_eq!(left(), [""; 0]);

    // Over the limit: the server stops reading, and says why.
    let out = r.void_with_stdin(&args, vec![0; 30_000_000]);
    assert!(stderr(&out).contains("20 MB"), "{}", stderr(&out));
    assert_eq!(left(), [""; 0]);

    // What the server gets when the client is stopped: 5 bytes out of 9.
    let out = Command::cargo_bin("void")
        .unwrap()
        .env("HOME", r.dir.path())
        .env_remove("VOID_HOOK")
        .env_remove("VOID_MCP")
        .arg("--config")
        .arg(&config)
        .args(&args)
        .arg("--stdin-framed")
        .write_stdin(b"\0\0\0\x09hello".to_vec())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("ended before the end"),
        "{}",
        stderr(&out)
    );
    assert_eq!(left(), [""; 0]);
}

/// An archive made through the `run` tool shows in the `inbox` tool at once,
/// although `void mcp` keeps its context between two calls.
#[test]
fn mcp_reads_see_what_its_run_tool_wrote() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;

    let r = Remote::new(None);
    let path = format!(
        "{}:{}",
        r.bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut mcp = std::process::Command::new(assert_cmd::cargo::cargo_bin("void"))
        .env("PATH", path)
        .env("HOME", r.dir.path())
        .env_remove("VOID_HOOK")
        .env_remove("VOID_MCP")
        .arg("--config")
        .arg(&r.client_config)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = mcp.stdin.take().unwrap();
    let mut lines = BufReader::new(mcp.stdout.take().unwrap()).lines();
    let mut request = |id: u64, method: &str, params: serde_json::Value| -> String {
        let request = serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(stdin, "{request}").unwrap();
        let answer = format!("\"id\":{id}");
        lines
            .by_ref()
            .map(|line| line.expect("void mcp answers"))
            .find(|line| line.contains(&answer))
            .expect("void mcp answers")
    };
    request(
        1,
        "initialize",
        serde_json::json!({"protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "t", "version": "0"}}),
    );
    let inbox = serde_json::json!({"name": "inbox", "arguments": {}});
    let before = request(2, "tools/call", inbox.clone());
    assert!(before.contains("PANGOLIN"), "{before}");
    let archive = serde_json::json!({"name": "run", "arguments": {"args": ["archive", "m1"]}});
    let archived = request(3, "tools/call", archive);
    assert!(archived.contains("archived_count"), "{archived}");
    let after = request(4, "tools/call", inbox);
    assert!(!after.contains("PANGOLIN"), "{after}");
    drop(stdin);
    mcp.wait().unwrap();
}
