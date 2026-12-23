//! Read-path smoke tests against a real, seeded on-disk store.
//!
//! We seed `<store>/void.db` using void-core's public `Database::open` +
//! `upsert_conversation` / `upsert_message`, then run the read commands and
//! assert exit 0 and that seeded content appears in stdout (JSON output).

mod common;

use common::SeededStore;
use predicates::prelude::*;

#[test]
fn inbox_shows_seeded_messages() {
    let sb = SeededStore::new();
    sb.cmd()
        .arg("inbox")
        .assert()
        .success()
        .stdout(predicate::str::contains("ZEBRAFISH"))
        .stdout(predicate::str::contains("QUOKKA"));
}

#[test]
fn search_finds_seeded_message() {
    let sb = SeededStore::new();
    sb.cmd()
        .args(["search", "ZEBRAFISH"])
        .assert()
        .success()
        .stdout(predicate::str::contains("ZEBRAFISH"))
        .stdout(predicate::str::contains("QUOKKA").not());
}

#[test]
fn conversations_lists_seeded_conversations() {
    let sb = SeededStore::new();
    sb.cmd()
        .arg("conversations")
        .assert()
        .success()
        .stdout(predicate::str::contains("Direct With Alice"))
        .stdout(predicate::str::contains("general-announcements"));
}

#[test]
fn messages_shows_messages_for_conversation() {
    let sb = SeededStore::new();
    sb.cmd()
        .args(["messages", "c-dm"])
        .assert()
        .success()
        .stdout(predicate::str::contains("ZEBRAFISH"));
}

#[test]
fn contacts_lists_seeded_senders() {
    let sb = SeededStore::new();
    sb.cmd()
        .arg("contacts")
        .assert()
        .success()
        .stdout(predicate::str::contains("alice@example.com"));
}

#[test]
fn channels_lists_only_channel_conversations() {
    let sb = SeededStore::new();
    // `channels` excludes DMs (kind = dm), includes group/channel.
    sb.cmd()
        .arg("channels")
        .assert()
        .success()
        .stdout(predicate::str::contains("general-announcements"))
        .stdout(predicate::str::contains("Direct With Alice").not());
}

/// CLI-21: a batch where an item failed exits non-zero, with the per-item
/// rows on stdout and a top-level `error`.
#[test]
fn archive_with_unknown_id_exits_non_zero() {
    let sb = SeededStore::new();
    let out = sb
        .cmd()
        .args(["archive", "no-such-message"])
        .output()
        .expect("run void");
    assert!(!out.status.success(), "{out:?}");
    let stdout: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json envelope");
    assert_eq!(stdout["error"], "1 of 1 item(s) failed");
    assert_eq!(stdout["data"][0]["message_id"], "no-such-message");
    assert!(String::from_utf8_lossy(&out.stderr).contains("1 of 1 item(s) failed"));
}

fn inbox_json(sb: &SeededStore, args: &[&str]) -> serde_json::Value {
    let out = sb.cmd().arg("inbox").args(args).output().expect("run void");
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice(&out.stdout).expect("json envelope")
}

fn bodies(v: &serde_json::Value) -> String {
    v["data"].to_string()
}

#[test]
fn inbox_page_past_the_end_is_empty_not_an_error() {
    let sb = SeededStore::new();
    let v = inbox_json(&sb, &["--size", "1", "--page", "99"]);
    assert_eq!(v["data"].as_array().unwrap().len(), 0, "{v}");
    assert_eq!(v["error"], serde_json::Value::Null);
    assert_eq!(v["pagination"]["has_more"], false, "{v}");
}

#[test]
fn inbox_connector_filter() {
    let sb = SeededStore::new();
    assert!(bodies(&inbox_json(&sb, &["--connector", "slack"])).contains("ZEBRAFISH"));
    assert!(!bodies(&inbox_json(&sb, &["--connector", "gmail"])).contains("ZEBRAFISH"));
}

#[test]
fn inbox_hides_muted_and_archived_unless_asked() {
    let sb = SeededStore::new();
    let db = sb.db();
    db.update_conversation_mute("c-dm", true).unwrap();
    db.mark_message_archived_with_context("m2").unwrap();
    drop(db);

    let default = bodies(&inbox_json(&sb, &[]));
    assert!(!default.contains("ZEBRAFISH"), "muted hidden: {default}");
    assert!(!default.contains("QUOKKA"), "archived hidden: {default}");
    assert!(bodies(&inbox_json(&sb, &["--include-muted"])).contains("ZEBRAFISH"));
    assert!(bodies(&inbox_json(&sb, &["--all"])).contains("QUOKKA"));
}
