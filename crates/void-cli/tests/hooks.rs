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

fn edit(sb: &SeededStore, args: &[&str]) -> assert_cmd::assert::Assert {
    sb.cmd().args(["hook", "edit"]).args(args).assert()
}

/// A disabled hook with every optional setting away from its default.
fn create_full(sb: &SeededStore) -> serde_json::Value {
    sb.cmd()
        .args(CREATE)
        .args(["--connector", "gmail", "--from", "alice@example.com"])
        .args(["--extra-arg", "--model", "--extra-arg", "haiku"])
        .args(["--max-message-age-secs", "0", "--timeout-secs", "30"])
        .args(["--active-days", "mon,tue", "--active-start", "08:00"])
        .args(["--active-utc-offset", "-5"])
        .assert()
        .success();
    sb.cmd()
        .args(["hook", "disable", "alerts"])
        .assert()
        .success();
    let hook = show(sb, "alerts");
    assert_eq!(hook["extra_args"], serde_json::json!(["--model", "haiku"]));
    assert_eq!(hook["max_message_age_secs"], 0);
    assert_eq!(hook["active_window"]["utc_offset_hours"], -5);
    hook
}

#[test]
fn edit_changes_only_the_given_fields_and_prints_the_hook() {
    let sb = SeededStore::new();
    let mut expected = create_full(&sb);
    let out = edit(&sb, &["alerts", "--prompt", "new", "--active-end", "19:00"]).success();
    expected["prompt"]["text"] = "new".into();
    expected["active_window"]["end"] = "19:00".into();
    let printed: serde_json::Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(printed["data"], expected);
    assert_eq!(show(&sb, "alerts"), expected);

    edit(&sb, &["alerts", "--match", "urgent"]).success();
    expected["trigger"]["match"] = "urgent".into();
    assert_eq!(show(&sb, "alerts"), expected);

    edit(&sb, &["alerts", "--clear-filters", "--kind", "dm"]).success();
    edit(&sb, &["alerts", "--clear-extra-args", "--clear-connector"]).success();
    edit(&sb, &["alerts", "--clear-active-window"]).success();
    let hook = show(&sb, "alerts");
    assert_eq!(
        hook["trigger"],
        serde_json::json!({ "type": "new_message", "kind": ["dm"] })
    );
    assert!(hook.get("extra_args").is_none() && hook.get("active_window").is_none());
    assert_eq!(hook["enabled"], false);
}

#[test]
fn edit_switches_the_trigger_type() {
    let sb = SeededStore::new();
    create_full(&sb);
    edit(&sb, &["alerts", "--trigger", "schedule"])
        .failure()
        .stderr(predicate::str::contains("--cron is required"));
    edit(
        &sb,
        &["alerts", "--trigger", "schedule", "--cron", "0 8 * * *"],
    )
    .success();
    let hook = show(&sb, "alerts");
    assert_eq!(
        hook["trigger"],
        serde_json::json!({ "type": "schedule", "cron": "0 8 * * *" })
    );
    assert_eq!(hook["max_message_age_secs"], 3600);
    edit(&sb, &["alerts", "--from", "bob@example.com"])
        .failure()
        .stderr(predicate::str::contains("only apply to"));
    edit(&sb, &["alerts", "--trigger", "new_message"]).success();
    assert_eq!(
        show(&sb, "alerts")["trigger"],
        serde_json::json!({ "type": "new_message" })
    );
}

#[test]
fn refused_edits_change_nothing() {
    let sb = SeededStore::new();
    let before = create_full(&sb);
    sb.cmd()
        .args(["hook", "create", "--name", "other", "--prompt", "p"])
        .args(["--trigger", "schedule", "--cron", "0 8 * * *"])
        .assert()
        .success();
    for args in [
        &["alerts", "--prompt", "new", "--name", "Other"][..],
        &["alerts", "--prompt", "new", "--agent", "sh"],
        &["alerts", "--prompt", "new", "--match", "("],
        &["alerts", "--prompt", "new", "--active-start", "25:00"],
        &["alerts", "--prompt", "new", "--cron", "0 8 * * *"],
        &["alerts"],
        &["missing", "--prompt", "new"],
    ] {
        edit(&sb, args).failure();
        assert_eq!(show(&sb, "alerts"), before, "{args:?}");
    }
    edit(&sb, &["other", "--cron", "nope"])
        .failure()
        .stderr(predicate::str::contains("Invalid cron expression"));
    edit(&sb, &["other", "--active-start", "08:00"])
        .failure()
        .stderr(predicate::str::contains("--active-days"));
}

#[test]
fn renaming_keeps_the_execution_log() {
    let sb = SeededStore::new();
    create_full(&sb);
    sb.db()
        .insert_hook_log(&void_core::hooks::HookLogInsert {
            hook_name: "alerts",
            trigger_type: "new_message",
            started_at: 1_700_000_000,
            duration_ms: 1,
            success: true,
            result: Some("PANGOLIN"),
            error: None,
            message_id: None,
            input_prompt: None,
            raw_output: None,
        })
        .unwrap();
    edit(&sb, &["alerts", "--name", "vip"]).success();
    sb.cmd().args(["hook", "show", "alerts"]).assert().failure();
    assert_eq!(show(&sb, "vip")["name"], "vip");
    sb.cmd()
        .args(["hook", "log", "--hook", "vip"])
        .assert()
        .success()
        .stdout(predicate::str::contains("PANGOLIN"));
}
