//! `void hook` commands against a seeded on-disk store and its hooks directory.

mod common;

use common::SeededStore;
use predicates::prelude::*;

const CREATE: [&str; 8] = [
    "hook",
    "create",
    "--name",
    "alerts",
    "--trigger",
    "new_message",
    "--prompt",
    "tell me",
];

fn show(sb: &SeededStore, name: &str) -> serde_json::Value {
    let out = sb.cmd().args(["hook", "show", name]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["data"].take()
}

#[test]
fn create_stores_the_filters() {
    let sb = SeededStore::new();
    sb.cmd()
        .args(CREATE)
        .args(["--connector", "gmail", "--connection", "me@example.com"])
        .args(["--from", "alice@example.com", "--from", "*@example.org"])
        .args(["--conversation", "c-dm", "--kind", "dm", "--kind", "THREAD"])
        .args(["--match", "(?i)urgent"])
        .assert()
        .success();
    assert_eq!(
        show(&sb, "alerts")["trigger"],
        serde_json::json!({
            "type": "new_message",
            "connector": "gmail",
            "connection": "me@example.com",
            "from": ["alice@example.com", "*@example.org"],
            "conversation": ["c-dm"],
            "kind": ["dm", "thread"],
            "match": "(?i)urgent",
        })
    );
}

#[test]
fn create_refuses_invalid_filters() {
    let sb = SeededStore::new();
    for (args, error) in [
        (["--match", "("], "invalid regex"),
        (["--from", ""], "empty value"),
        (["--kind", "dms"], "unknown conversation kind"),
    ] {
        sb.cmd()
            .args(CREATE)
            .args(args)
            .assert()
            .failure()
            .stderr(predicate::str::contains(error));
    }
    sb.cmd()
        .args(["hook", "create", "--name", "cron", "--prompt", "p"])
        .args(["--trigger", "schedule", "--cron", "0 8 * * *"])
        .args(["--from", "alice@example.com"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("only apply to new_message"));
    sb.cmd()
        .args(["hook", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("alerts").not());
}

#[test]
fn test_names_the_filter_that_rejects_and_starts_no_agent() {
    let sb = SeededStore::new();
    sb.cmd()
        .args(CREATE)
        .args(["--from", "alice@example.com", "--kind", "channel"])
        .assert()
        .success();
    for (message, filter) in [("m1", "`kind`"), ("m2", "`from`")] {
        sb.cmd()
            .args(["hook", "test", "alerts", "--message-id", message])
            .assert()
            .success()
            .stdout("")
            .stderr(predicate::str::contains(format!("rejected by {filter}")))
            .stderr(predicate::str::contains("Executing hook").not());
    }
}
