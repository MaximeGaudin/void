//! CLI contract tests: assert the command surface is stable.
//!
//! - `<cmd> --help` exits 0 and prints usage for every top-level command.
//! - `--help` / `--version` exit 0.
//! - Required-arg violations exit non-zero with a useful message.
//!
//! These tests never touch the real store/config: required-arg violations are
//! caught by clap before any IO, and the few that reach runtime are given an
//! isolated `--store`/`--config` (see helpers below).

use assert_cmd::Command;
use predicates::prelude::*;
use tempfile::TempDir;

fn void() -> Command {
    Command::cargo_bin("void").expect("void binary should be built")
}

/// Isolated store dir + config path so runtime-level argument checks never
/// read or write real user data.
struct Sandbox {
    _dir: TempDir,
    store: String,
    config: String,
}

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = dir.path().join("store").to_string_lossy().into_owned();
        let config = dir
            .path()
            .join("config.toml")
            .to_string_lossy()
            .into_owned();
        std::fs::create_dir_all(&store).expect("create store dir");
        Self {
            _dir: dir,
            store,
            config,
        }
    }

    fn cmd(&self) -> Command {
        let mut c = void();
        c.arg("--store")
            .arg(&self.store)
            .arg("--config")
            .arg(&self.config);
        c
    }
}

const TOP_LEVEL_COMMANDS: &[&str] = &[
    "inbox",
    "search",
    "conversations",
    "messages",
    "message",
    "watch",
    "contacts",
    "me",
    "channels",
    "calendar",
    "send",
    "reply",
    "react",
    "edit",
    "delete",
    "forward",
    "read",
    "unread",
    "archive",
    "unarchive",
    "mute",
    "gmail",
    "slack",
    "whatsapp",
    "telegram",
    "linkedin",
    "hn",
    "hook",
    "sync",
    "doctor",
    "remote",
    "mcp",
    "setup",
];

#[test]
fn every_command_help_exits_zero_and_prints_usage() {
    for cmd in TOP_LEVEL_COMMANDS {
        void()
            .args([cmd, "--help"])
            .assert()
            .success()
            .stdout(predicate::str::contains("Usage:"));
    }
}

#[test]
fn top_level_help_exits_zero() {
    void()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("Usage:"))
        .stdout(predicate::str::contains("communication CLI"));
}

#[test]
fn version_exits_zero() {
    void()
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains("void"));
}

// --- Required-arg violations ---

#[test]
fn send_without_recipient_fails_with_message() {
    void()
        .arg("send")
        .arg("--via")
        .arg("whatsapp")
        .arg("--message")
        .arg("hi")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("required"))
        .stderr(predicate::str::contains("--to"))
        .stderr(predicate::str::contains("--conversation"));
}

#[test]
fn send_without_via_fails_with_message() {
    // clap-level failure: missing required --via/--message. No IO performed.
    void()
        .arg("send")
        .assert()
        .failure()
        .stderr(predicate::str::contains("required arguments"))
        .stderr(predicate::str::contains("--via"));
}

#[test]
fn reply_without_args_fails_with_message() {
    // clap-level failure: missing positional <MESSAGE_ID> and required --message.
    void()
        .arg("reply")
        .assert()
        .failure()
        .stderr(predicate::str::contains("required arguments"))
        .stderr(predicate::str::contains("--message"));
}

#[test]
fn archive_without_ids_or_before_fails_with_message() {
    // Runtime-level failure (exit 1): needs an isolated store so the empty-db
    // check is reached without touching real data.
    let sb = Sandbox::new();
    sb.cmd()
        .arg("archive")
        .assert()
        .failure()
        .stderr(predicate::str::contains("message ID is required"))
        .stderr(predicate::str::contains("--before"));
}

#[test]
fn inbox_with_bogus_connector_fails_with_message() {
    let sb = Sandbox::new();
    sb.cmd()
        .args(["inbox", "--connector", "bogus"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("Unknown connector"))
        .stderr(predicate::str::contains("bogus"));
}

#[test]
fn gmail_search_and_thread_help_include_live() {
    void()
        .args(["gmail", "search", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("--live"));
    void()
        .args(["gmail", "thread", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("--live"))
        .stdout(predicate::str::contains("--html"));
}

#[test]
fn calendar_create_and_update_help_include_visibility() {
    for sub in ["create", "update"] {
        void()
            .args(["calendar", sub, "--help"])
            .assert()
            .success()
            .stdout(predicate::str::contains("--visibility"))
            .stdout(predicate::str::contains("--transparency"));
    }
}

#[test]
fn calendar_update_rejects_unknown_visibility() {
    void()
        .args(["calendar", "update", "ev1", "--visibility", "secret"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("private"));
}

/// #190: GitHub has no way back from "done"; saying so is not an error.
#[test]
fn unarchive_says_when_only_void_restored_the_message() {
    use void_core::models::{Conversation, ConversationKind, Message};
    let sb = Sandbox::new();
    std::fs::write(
        &sb.config,
        "[[connections]]\nid = \"gh\"\ntype = \"github\"\ntoken = \"t\"\nusername = \"u\"\n",
    )
    .unwrap();
    let path = std::path::Path::new(&sb.store).join("void.db");
    let db = void_core::db::Database::open(&path).unwrap();
    db.upsert_conversation(&Conversation {
        id: "c".into(),
        connection_id: "gh".into(),
        connector: "github".into(),
        external_id: "github_gh_o/r".into(),
        name: Some("o/r".into()),
        kind: ConversationKind::Channel,
        last_message_at: None,
        unread_count: None,
        is_muted: false,
        metadata: None,
    })
    .unwrap();
    db.upsert_message(&Message {
        is_archived: true,
        ..Message::new("github", "gh", "c", "m1", "github_gh_notification_1")
    })
    .unwrap();

    let out = sb.cmd().args(["unarchive", "m1"]).assert().success();
    let json: serde_json::Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    let row = &json["data"][0];
    assert_eq!(row["unarchived_count"], 1, "{json}");
    assert_eq!(row["remote_synced"], false);
    assert!(row["note"].as_str().unwrap().contains("void only"));
}
