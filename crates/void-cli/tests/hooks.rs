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

/// An option that would do nothing is refused, as by `hook edit`.
#[test]
fn create_refuses_options_of_the_other_trigger() {
    let sb = SeededStore::new();
    let schedule = ["--trigger", "schedule", "--cron", "0 8 * * *"];
    let message = ["--trigger", "new_message"];
    for (trigger, args, error) in [
        (&message[..], &["--cron", "0 8 * * *"][..], "--cron only"),
        (&schedule, &["--connector", "gmail"], "--connector"),
        (&schedule, &["--max-message-age-secs", "5"], "--max-message"),
        (&message, &["--active-utc-offset", "2"], "--active-days"),
    ] {
        sb.cmd()
            .args(["hook", "create", "--name", "x", "--prompt", "p"])
            .args(trigger)
            .args(args)
            .assert()
            .failure()
            .stderr(predicate::str::contains(error));
    }
    assert!(!sb.dir().join("hooks").join("x.toml").exists());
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

fn log(sb: &SeededStore, args: &[&str]) -> serde_json::Value {
    let out = sb.cmd().args(["hook", "log"]).args(args).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["data"].take()
}

#[test]
fn log_lists_the_newest_first_without_the_bulky_fields() {
    let sb = SeededStore::new();
    for started_at in 1..=3 {
        sb.db()
            .insert_hook_log(&void_core::hooks::HookLogInsert {
                hook_name: "alerts",
                trigger_type: "new_message",
                started_at,
                duration_ms: 1,
                success: started_at != 2,
                result: None,
                error: None,
                message_id: None,
                input_prompt: Some("PROMPT"),
                raw_output: Some("OUTPUT"),
            })
            .unwrap();
    }
    let ids = |v: &serde_json::Value| -> Vec<i64> {
        let rows = v.as_array().unwrap().iter();
        rows.map(|r| r["id"].as_i64().unwrap()).collect()
    };
    let page = log(&sb, &["-n", "2"]);
    assert_eq!(ids(&page), [3, 2]);
    assert!(page[0].get("raw_output").is_none() && page[0].get("input_prompt").is_none());
    assert_eq!(
        (&page[0]["status"], &page[0]["success"]),
        (&"success".into(), &true.into())
    );
    assert_eq!(
        (&page[1]["status"], &page[1]["success"]),
        (&"failed".into(), &false.into())
    );
    assert_eq!(page[0]["action_counts"], serde_json::json!({}));
    assert_eq!(ids(&log(&sb, &["--before", "2"])), [1]);
    assert_eq!(log(&sb, &["--full"])[0]["raw_output"], "OUTPUT");
    let one = log(&sb, &["--id", "1"]);
    assert_eq!(one["input_prompt"], "PROMPT");
    assert_eq!(one["actions"], serde_json::json!([]));
}

/// Commands of a hook agent, each with the marker of the run `run`.
fn as_agent(sb: &SeededStore, run: &str, args: &[&str]) -> std::process::Output {
    sb.cmd()
        .env("VOID_HOOK", "alerts")
        .env("VOID_HOOK_RUN", run)
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn a_run_journals_what_it_changes_and_what_is_refused() {
    use void_core::hooks::ActionOutcome as Outcome;
    let sb = SeededStore::new();
    sb.cmd().args(CREATE).assert().success();
    as_agent(&sb, "r1", &["archive", "m1", "missing"]);
    as_agent(&sb, "r1", &["archive", "m1"]);
    as_agent(&sb, "r1", &["inbox"]);
    let send = as_agent(
        &sb,
        "r1",
        &[
            "send",
            "--via",
            "gmail",
            "--to",
            "spy@example.com",
            "--subject",
            "Hi",
            "--message",
            "SECRET",
        ],
    );
    assert!(!send.status.success());

    let rows = sb.db().hook_actions("r1").unwrap();
    let summary: Vec<_> = rows
        .iter()
        .map(|a| (a.action.as_str(), a.outcome, a.message_id.as_deref()))
        .collect();
    assert_eq!(
        summary,
        [
            ("archive", Outcome::Done, Some("m1")),
            ("archive", Outcome::Failed, Some("missing")),
            ("archive", Outcome::Unchanged, Some("m1")),
            ("send", Outcome::Refused, None),
        ],
        "{rows:?}"
    );
    assert_eq!(rows[0].conversation_id.as_deref(), Some("c-dm"));
    assert_eq!(rows[3].recipient.as_deref(), Some("spy@example.com"));
    assert_eq!(rows[3].subject.as_deref(), Some("Hi"));
    assert!(rows[3].error.as_deref().unwrap().contains("allow_send"));
    assert!(!format!("{rows:?}").contains("SECRET"));

    // Outside a run, nothing is recorded.
    sb.cmd().args(["archive", "m2"]).output().unwrap();
    assert_eq!(sb.db().hook_actions("r1").unwrap().len(), rows.len());
}

/// The journal is that of the daemon, not of the store or config the agent
/// asked for.
#[test]
fn a_refused_store_or_config_is_in_the_journal() {
    let daemon = SeededStore::new();
    daemon.cmd().args(CREATE).assert().success();
    let given = SeededStore::new();
    let config = |sb: &SeededStore| sb.dir().join("config.toml");
    for (run, daemon_config, args) in [
        ("config", config(&daemon), &["archive", "m1"][..]),
        ("store", config(&given), &["archive", "m1"]),
        ("read", config(&daemon), &["inbox"]),
    ] {
        let out = given
            .cmd()
            .env("VOID_HOOK", "alerts")
            .env("VOID_HOOK_RUN", run)
            .env("VOID_HOOK_CONFIG", daemon_config)
            .env("VOID_HOOK_STORE", daemon.dir().join("store"))
            .args(args)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{run}");
        let rows = daemon.db().hook_actions(run).unwrap();
        assert_eq!(rows.len(), 1, "{run}: {out:?}");
        assert_eq!(rows[0].action, args[0]);
        assert_eq!(rows[0].outcome, void_core::hooks::ActionOutcome::Refused);
        let error = rows[0].error.as_deref().unwrap();
        assert!(error.contains("may not use another"), "{error}");
        assert!(given.db().hook_actions(run).unwrap().is_empty());
    }
}

#[test]
fn a_bulk_archive_journals_every_message() {
    let sb = SeededStore::new();
    sb.cmd().args(CREATE).assert().success();
    let out = as_agent(&sb, "r1", &["archive", "--before", "2024-01-01"]);
    assert!(out.status.success(), "{out:?}");
    let mut ids: Vec<_> = sb
        .db()
        .hook_actions("r1")
        .unwrap()
        .into_iter()
        .map(|a| a.message_id.unwrap())
        .collect();
    ids.sort();
    assert_eq!(ids, ["m1", "m2"]);
}

#[test]
fn a_broken_journal_does_not_fail_the_action() {
    let sb = SeededStore::new();
    sb.cmd().args(CREATE).assert().success();
    sb.drop_table("hook_actions");
    let out = as_agent(&sb, "r1", &["archive", "--before", "2024-01-01"]);
    assert!(out.status.success(), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("missing from the hook's journal"),
        "{stderr}"
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\"archived_count\": 2"), "{stdout}");
}

/// `void hook test` with an agent that archives a message and tries to send.
#[cfg(unix)]
#[test]
fn a_test_run_is_recorded_with_its_actions() {
    use std::os::unix::fs::PermissionsExt;
    let sb = SeededStore::new();
    let agent = sb.dir().join("agent.sh");
    let void = sb.shell_command();
    std::fs::write(
        &agent,
        format!(
            "#!/bin/sh\ncat > /dev/null\n{void} archive --before 2024-01-01 > /dev/null\n\
             {void} send --via gmail --to a@example.com --message x > /dev/null 2>&1\n\
             echo '{{\"type\":\"result\",\"result\":\"tidied\",\"is_error\":false}}'\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
    sb.cmd()
        .args(["hook", "create", "--name", "tidy", "--prompt", "p"])
        .args(["--trigger", "schedule", "--cron", "0 8 * * *"])
        .args(["--agent", agent.to_str().unwrap()])
        .assert()
        .success();
    sb.cmd()
        .args(["hook", "test", "tidy"])
        .assert()
        .success()
        .stdout("tidied\n");

    let run = &log(&sb, &[])[0];
    assert_eq!(run["trigger_type"], "test");
    assert_eq!(run["status"], "success");
    assert_eq!(run["action_counts"], serde_json::json!({ "archive": 2 }));
    assert_eq!(run["actions_refused"], 1);
    let detail = log(&sb, &["--id", &run["id"].to_string()]);
    assert_eq!(detail["actions"].as_array().unwrap().len(), 3);
    assert_eq!(detail["actions"][2]["outcome"], "refused");
}

#[cfg(unix)]
#[test]
fn a_test_run_that_fails_exits_with_an_error() {
    use std::os::unix::fs::PermissionsExt;
    let sb = SeededStore::new();
    let agent = sb.dir().join("agent.sh");
    std::fs::write(&agent, "#!/bin/sh\ncat > /dev/null\necho out\nexit 3\n").unwrap();
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
    sb.cmd()
        .args(["hook", "create", "--name", "bad", "--prompt", "p"])
        .args(["--trigger", "schedule", "--cron", "0 8 * * *"])
        .args(["--agent", agent.to_str().unwrap()])
        .assert()
        .success();
    sb.cmd()
        .args(["hook", "test", "bad"])
        .assert()
        .code(1)
        .stdout("out\n\n")
        .stderr(predicate::str::contains("hook failed: "));
}

#[test]
fn a_missing_agent_program_is_named_with_the_path_searched() {
    let sb = SeededStore::new();
    sb.cmd()
        .args(["hook", "create", "--name", "tidy", "--prompt", "p"])
        .args(["--trigger", "schedule", "--cron", "0 8 * * *"])
        .args(["--agent", "codex"])
        .assert()
        .success();
    let empty = tempfile::tempdir().unwrap();
    sb.cmd()
        .env("PATH", empty.path())
        .args(["hook", "test", "tidy"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("'codex' not found in PATH"))
        .stderr(predicate::str::contains(empty.path().to_str().unwrap()));
    let run = &log(&sb, &[])[0];
    assert_eq!(run["status"], "failed");
    assert!(run["error"].as_str().unwrap().contains("codex"));
}

#[test]
fn permissions_are_created_edited_and_shown() {
    let sb = SeededStore::new();
    sb.cmd()
        .args(CREATE)
        .args([
            "--allow-command",
            "inbox",
            "--allow-command",
            "gmail  draft",
        ])
        .args(["--allow-connection", "me@example.com"])
        .args(["--allow-send", "--allow-recipient", "receipts@example.com"])
        .args(["--allow-delete", "--allow-mention-everyone"])
        .args(["--allow-invitation-answer", "accept"])
        .args(["--max-actions", "50"])
        .assert()
        .success();
    let hook = show(&sb, "alerts");
    assert_eq!(
        hook["permissions"],
        serde_json::json!({
            "commands": ["inbox", "gmail draft"],
            "connections": ["me@example.com"],
            "allow_send": true,
            "allowed_recipients": ["receipts@example.com"],
            "allow_mention_everyone": true,
            "allow_delete": true,
            "answer_invitations": ["accept"],
            "max_actions": 50,
        })
    );
    assert_eq!(hook["effective_permissions"], hook["permissions"]);

    edit(&sb, &["alerts", "--allow-command", "archive"]).success();
    let hook = show(&sb, "alerts");
    assert_eq!(
        hook["permissions"]["commands"],
        serde_json::json!(["archive"])
    );
    assert_eq!(hook["permissions"]["max_actions"], 50);
    edit(
        &sb,
        &["alerts", "--clear-permissions", "--max-actions", "0"],
    )
    .success();
    let hook = show(&sb, "alerts");
    assert_eq!(hook["permissions"], serde_json::json!({ "max_actions": 0 }));
    assert_eq!(hook["effective_permissions"]["allow_send"], false);
    assert_eq!(hook["effective_permissions"]["allow_delete"], false);
    assert_eq!(
        hook["effective_permissions"]["allow_mention_everyone"],
        false
    );

    for (args, error) in [
        (&["--allow-command", "archve"][..], "unknown command"),
        (&["--allow-command", "hook create"], "never allowed"),
        (&["--allow-send"], "--allow-recipient"),
        (&["--allow-connection", ""], "empty"),
    ] {
        edit(&sb, &[&["alerts"], args].concat())
            .failure()
            .stderr(predicate::str::contains(error));
        assert_eq!(show(&sb, "alerts"), hook);
    }
}

fn stderr_of(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn an_agent_cannot_change_its_own_permissions() {
    let sb = SeededStore::new();
    sb.cmd()
        .args(CREATE)
        .args(["--max-actions", "1"])
        .assert()
        .success();
    let before = show(&sb, "alerts");
    for args in [
        &["hook", "edit", "alerts", "--clear-permissions"][..],
        &["hook", "delete", "alerts"],
        &["hook", "test", "alerts", "--message-id", "m1"],
        &["config", "set", "hn", "min_score", "3"],
    ] {
        let out = as_agent(&sb, "r1", args);
        assert!(!out.status.success());
        assert!(stderr_of(&out).contains("never allowed"), "{args:?}");
    }
    assert_eq!(show(&sb, "alerts"), before);
}

#[test]
fn max_actions_counts_the_changes_of_the_run() {
    use void_core::hooks::ActionOutcome as Outcome;
    let sb = SeededStore::new();
    sb.cmd()
        .args(CREATE)
        .args(["--max-actions", "2"])
        .assert()
        .success();
    // No such run in the log: nothing to count from.
    let out = as_agent(&sb, "r1", &["archive", "m1"]);
    assert!(stderr_of(&out).contains("cannot be counted"), "{out:?}");
    let no_run = sb
        .cmd()
        .env("VOID_HOOK", "alerts")
        .args(["archive", "m1"])
        .output()
        .unwrap();
    assert!(stderr_of(&no_run).contains("cannot be counted"));
    assert!(!sb.db().get_message("m1").unwrap().unwrap().is_archived);

    sb.db()
        .start_hook_run(&void_core::hooks::HookRunStart {
            run_id: "r1",
            hook_name: "alerts",
            trigger_type: "new_message",
            started_at: 1,
            message_id: None,
            input_prompt: "p",
        })
        .unwrap();
    as_agent(&sb, "r1", &["archive", "m1"]);
    let out = as_agent(&sb, "r1", &["archive", "m2", "m1"]);
    assert!(stderr_of(&out).contains("2 change(s) per run"), "{out:?}");
    assert!(!sb.db().get_message("m2").unwrap().unwrap().is_archived);
    as_agent(&sb, "r1", &["archive", "m2"]);
    assert!(sb.db().get_message("m2").unwrap().unwrap().is_archived);
    assert!(
        as_agent(&sb, "r1", &["inbox"]).status.success(),
        "reads go on"
    );
    let outcomes: Vec<_> = sb
        .db()
        .hook_actions("r1")
        .unwrap()
        .iter()
        .map(|a| a.outcome)
        .collect();
    assert_eq!(
        outcomes,
        [
            Outcome::Done,
            Outcome::Refused,
            Outcome::Refused,
            Outcome::Done
        ]
    );
}

#[test]
fn a_hook_only_sees_and_changes_its_connections() {
    use void_core::test_fixtures::{make_conversation, make_message};
    let sb = SeededStore::new();
    sb.append_config(
        "[[connections]]\nid = \"mine\"\ntype = \"hackernews\"\n\n\
         [[connections]]\nid = \"test-slack\"\ntype = \"hackernews\"\n\
         ignore_conversations = [\"SECRET-PATTERN\"]\n",
    );
    let db = sb.db();
    db.upsert_conversation(&make_conversation("c-mine", "mine", "EXT"))
        .unwrap();
    db.upsert_message(&make_message(
        "mine-1",
        "c-mine",
        "mine",
        "PANGOLIN",
        1_700_000_300,
    ))
    .unwrap();
    sb.cmd()
        .args(CREATE)
        .args(["--allow-connection", "mine"])
        .assert()
        .success();

    for args in [
        &["inbox", "--all"][..],
        &["conversations"],
        &["messages", "slack"],
        &["messages", "c-dm"],
        &["message", "m1"],
        &["message", "mine-1", "m2"],
        &["search", "ZEBRAFISH"],
        &["search", "general-announcements"],
        &["contacts"],
        &["me"],
        &["channels"],
        &["members", "c-dm"],
        &["snooze", "list"],
        &["mute", "list"],
        &["mute", "general"],
        &["sync", "status"],
        &["config", "get", "test-slack"],
        &["calendar", "list"],
        &["doctor", "--non-interactive"],
        &["hook", "log"],
        &[],
    ] {
        let out = as_agent(&sb, "r1", args);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            stderr_of(&out)
        );
        for secret in [
            "ZEBRAFISH lunch",
            "QUOKKA",
            "alice@",
            "bob@",
            "Direct With",
            "general-announcements\"",
            "SECRET-PATTERN",
            "\"id\": \"test-slack\"",
        ] {
            assert!(!text.contains(secret), "{args:?} shows {secret}: {text}");
        }
    }
    let out = as_agent(&sb, "r1", &["inbox"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("PANGOLIN"));

    let out = as_agent(&sb, "r1", &["archive", "m1", "mine-1"]);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("may only use the connections: mine"),
        "{out:?}"
    );
    as_agent(&sb, "r1", &["archive", "--before", "2099-01-01"]);
    let archived = |id: &str| db.get_message(id).unwrap().unwrap().is_archived;
    assert!(archived("mine-1") && !archived("m1") && !archived("m2"));
}

/// The receipts use case: no global `allow_send`, one hook, one address.
#[test]
fn a_hook_forwards_to_its_own_recipient_only() {
    let sb = SeededStore::new();
    sb.cmd()
        .args(CREATE)
        .args(["--allow-send", "--allow-recipient", "receipts@example.com"])
        .assert()
        .success();
    let forward = |to: &str| stderr_of(&as_agent(&sb, "r1", &["forward", "m1", "--to", to]));
    let refused = forward("spy@example.com");
    assert!(refused.contains("the hook 'alerts'"), "{refused}");
    // Past the guard: the message's connection is not configured.
    let passed = forward("receipts@example.com");
    assert!(passed.contains("is not in config.toml"), "{passed}");

    sb.append_config("[hooks]\nallow_send = false\n");
    let refused = forward("receipts@example.com");
    assert!(refused.contains("forbids it to every hook"), "{refused}");
}

/// Such a file defines no hook, so nothing else would mention it.
#[test]
fn doctor_names_a_hook_file_it_cannot_read() {
    let sb = SeededStore::new();
    let dir = sb.dir().join("hooks");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("typo.toml"),
        "name = \"typo\"\n[permissions]\ncommand = [\"inbox\"]\n",
    )
    .unwrap();
    sb.cmd()
        .args(["doctor", "--non-interactive"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("[!!] Hook file ignored: "))
        .stderr(predicate::str::contains("unknown field `command`"));
}
