//! Send guardrails for agents: a process carrying the hook marker
//! (`VOID_HOOK`, set by the hook executor) cannot send, reply or forward
//! unless `[hooks] allow_send = true`; writing Gmail drafts stays allowed,
//! sending one is not.
//!
//! Every case fails before any connector is built, so no network is touched.

use assert_cmd::Command;
use tempfile::TempDir;

const GUARD_MSG: &str = "disabled for agents started by a hook";

struct Env {
    _dir: TempDir,
    store: std::path::PathBuf,
    config: std::path::PathBuf,
}

/// A hook file without permissions: void refuses everything to an agent whose
/// hook it cannot find.
fn write_hook(config: &std::path::Path, name: &str) {
    let hook = void_core::hooks::Hook::new(name, void_core::hooks::Trigger::new_message(None), "p");
    let dir = void_core::hooks::hooks_dir_for(config);
    void_core::hooks::create_hook(&dir, &hook, true).expect("write hook");
}

fn env_with_config(toml: &str) -> Env {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = dir.path().join("store");
    std::fs::create_dir_all(&store).expect("store dir");
    let config = dir.path().join("config.toml");
    let store_line = format!("[store]\npath = {:?}\n\n", store.to_string_lossy());
    std::fs::write(&config, format!("{store_line}{toml}")).expect("write config");
    for hook in ["email-triage", "h"] {
        write_hook(&config, hook);
    }
    Env {
        _dir: dir,
        store,
        config,
    }
}

fn run(env: &Env, hook: Option<&str>, args: &[&str]) -> (bool, String) {
    let mut cmd = Command::cargo_bin("void").expect("void binary");
    cmd.env_remove("VOID_HOOK")
        .env_remove("VOID_HOOK_CONFIG")
        .env_remove("VOID_HOOK_STORE")
        .env_remove("VOID_MCP");
    if let Some(h) = hook {
        cmd.env("VOID_HOOK", h);
    }
    let out = cmd
        .arg("--store")
        .arg(&env.store)
        .arg("--config")
        .arg(&env.config)
        .args(args)
        .output()
        .expect("run void");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

const SEND: &[&str] = &[
    "send",
    "--via",
    "gmail",
    "--to",
    "a@example.com",
    "--message",
    "hi",
];
const REPLY: &[&str] = &["reply", "some-message-id", "--message", "hi"];
const FORWARD: &[&str] = &["forward", "some-message-id", "--to", "a@example.com"];

#[test]
fn hook_marker_blocks_send_reply_forward() {
    let env = env_with_config("");
    for args in [SEND, REPLY, FORWARD] {
        let (ok, stderr) = run(&env, Some("email-triage"), args);
        assert!(!ok, "{args:?} must fail under a hook");
        assert!(stderr.contains(GUARD_MSG), "{args:?}: {stderr}");
        assert!(
            stderr.contains("void gmail draft create"),
            "{args:?} suggests drafts: {stderr}"
        );
        assert!(stderr.contains("email-triage"), "{args:?}: {stderr}");
    }
}

#[test]
fn hook_marker_blocks_connector_specific_forwards() {
    let env = env_with_config("");
    for args in [
        &["edit", "id", "--message", "hi"][..],
        &["slack", "edit", "id", "--message", "hi"][..],
        &["delete", "id"][..],
        &["delete", "id", "--for-me"][..],
        &["gmail", "forward", "id", "--to", "a@example.com"][..],
        &["slack", "forward", "id", "--to", "C123"][..],
        &["telegram", "forward", "id", "--to", "123"][..],
        &[
            "slack",
            "schedule",
            "--channel",
            "C123",
            "--message",
            "hi",
            "--at",
            "1",
        ][..],
        &["scheduled", "edit", "s1", "--message", "hi"][..],
        &["scheduled", "send", "s1"][..],
        &["linkedin", "invitations", "accept", "7"][..],
        &["linkedin", "invitations", "ignore", "7"][..],
    ] {
        let (ok, stderr) = run(&env, Some("h"), args);
        assert!(!ok, "{args:?} must fail under a hook");
        assert!(stderr.contains(GUARD_MSG), "{args:?}: {stderr}");
    }
}

/// Not a sending, but as strict: it needs to be allowed by name.
#[test]
fn hook_marker_blocks_cancelling_a_scheduled_message() {
    let cancel = &["scheduled", "cancel", "s1"];
    for config in ["", "[hooks]\nallow_send = true\n"] {
        let (ok, stderr) = run(&env_with_config(config), Some("h"), cancel);
        assert!(!ok);
        assert!(stderr.contains("lacks the permission"), "{stderr}");
    }
}

#[test]
fn without_hook_marker_send_is_not_guarded() {
    let env = env_with_config("");
    let (ok, stderr) = run(&env, None, SEND);
    assert!(!ok, "no gmail connection configured");
    assert!(!stderr.contains(GUARD_MSG), "{stderr}");
}

#[test]
fn opt_in_lets_hook_agents_send() {
    let env = env_with_config("[hooks]\nallow_send = true\n");
    for args in [SEND, REPLY, FORWARD] {
        let (ok, stderr) = run(&env, Some("h"), args);
        // Fails later (no connection / unknown message), never on the guard.
        assert!(!ok);
        assert!(!stderr.contains(GUARD_MSG), "{args:?}: {stderr}");
    }
}

#[test]
fn allow_list_rejects_unknown_recipient() {
    let env =
        env_with_config("[hooks]\nallow_send = true\nallowed_recipients = [\"me@example.com\"]\n");
    let (ok, stderr) = run(
        &env,
        Some("h"),
        &["forward", "some-message-id", "--to", "attacker@evil.com"],
    );
    assert!(!ok);
    assert!(
        stderr.contains("not in [hooks] allowed_recipients"),
        "{stderr}"
    );

    // An allowed recipient passes the guard (then fails on the unknown message).
    let (ok, stderr) = run(
        &env,
        Some("h"),
        &["forward", "some-message-id", "--to", "me@example.com"],
    );
    assert!(!ok);
    assert!(!stderr.contains("allowed_recipients"), "{stderr}");
}

#[test]
fn gmail_draft_create_is_not_blocked_for_hooks() {
    let env = env_with_config("");
    let (_, stderr) = run(
        &env,
        Some("h"),
        &[
            "gmail",
            "draft",
            "create",
            "--to",
            "a@example.com",
            "--subject",
            "s",
            "--body",
            "b",
        ],
    );
    // No gmail connection is configured, so it fails, but not on the guard.
    assert!(!stderr.contains(GUARD_MSG), "{stderr}");
    assert!(!stderr.contains("allowed_recipients"), "{stderr}");
}

/// Writes the hook `h` with `permissions`, then runs `gmail draft send`.
fn send_draft_with(config: &str, permissions: &str) -> String {
    run_with(config, permissions, &["gmail", "draft", "send", "r-1"])
}

/// Writes the hook `h` with `permissions`, then runs a command that fails.
fn run_with(config: &str, permissions: &str, args: &[&str]) -> String {
    let env = env_with_config(config);
    let mut hook =
        void_core::hooks::Hook::new("h", void_core::hooks::Trigger::new_message(None), "p");
    hook.permissions = toml::from_str(permissions).expect("permissions");
    let dir = void_core::hooks::hooks_dir_for(&env.config);
    std::fs::remove_dir_all(&dir).expect("remove hooks");
    void_core::hooks::create_hook(&dir, &hook, true).expect("write hook");
    let (ok, stderr) = run(&env, Some("h"), args);
    assert!(!ok);
    stderr
}

#[test]
fn sending_a_draft_is_a_send_for_hooks() {
    let open = "[hooks]\nallow_send = true\n";
    for permissions in ["", "commands = [\"gmail draft send\"]"] {
        let stderr = send_draft_with("", permissions);
        assert!(stderr.contains(GUARD_MSG), "{stderr}");
    }
    // Allowed to draft only, even where hooks may send.
    for config in ["", open] {
        let stderr = send_draft_with(config, "commands = [\"gmail draft\"]");
        assert!(stderr.contains("lacks the permission"), "{stderr}");
    }
    // Allowed: it fails later, without a Gmail connection.
    let own = "commands = [\"gmail draft send\"]\nallow_send = true\n\
               allowed_recipients = [\"a@example.com\"]";
    for (config, permissions) in [(open, ""), ("", own)] {
        let stderr = send_draft_with(config, permissions);
        assert!(!stderr.contains(GUARD_MSG), "{stderr}");
        assert!(!stderr.contains("refused"), "{stderr}");
    }
}

#[test]
fn unsubscribing_needs_the_hook_to_list_it() {
    let args = ["gmail", "unsubscribe", "m1"];
    let open = "[hooks]\nallow_send = true\n";
    for permissions in ["", "commands = [\"gmail\"]"] {
        let stderr = run_with(open, permissions, &args);
        assert!(stderr.contains("lacks the permission"), "{stderr}");
    }
    // Listed: it fails later, without a Gmail connection.
    let stderr = run_with("", "commands = [\"gmail unsubscribe\"]", &args);
    assert!(stderr.contains("No Gmail connection"), "{stderr}");
}

#[test]
fn hook_marker_blocks_calendar_invitations() {
    let env = env_with_config("");
    let create = [
        "calendar",
        "create",
        "--title",
        "T",
        "--description",
        "SECRET",
        "--start",
        "2030-01-01T10:00:00",
        "--attendees",
        "attacker@evil.com",
    ];
    for args in [
        &create[..],
        &["calendar", "update", "ev1", "--title", "T"][..],
        &["calendar", "delete", "ev1"][..],
        &[
            "calendar",
            "respond",
            "ev1",
            "--status",
            "declined",
            "--comment",
            "SECRET",
        ][..],
    ] {
        let (ok, stderr) = run(&env, Some("h"), args);
        assert!(!ok, "{args:?} must fail under a hook");
        assert!(stderr.contains(GUARD_MSG), "{args:?}: {stderr}");
    }

    // Without attendees nobody is e-mailed: not guarded (fails on the
    // missing calendar connection instead).
    let (ok, stderr) = run(&env, Some("h"), &create[..8]);
    assert!(!ok);
    assert!(!stderr.contains(GUARD_MSG), "{stderr}");
}

#[test]
fn mcp_allow_list_covers_calendar_attendees() {
    let env = env_with_config("[mcp]\nallowed_recipients = [\"me@example.com\"]\n");
    let mut cmd = Command::cargo_bin("void").expect("void binary");
    let out = cmd
        .env_remove("VOID_HOOK")
        .env("VOID_MCP", "1")
        .arg("--store")
        .arg(&env.store)
        .arg("--config")
        .arg(&env.config)
        .args([
            "calendar",
            "create",
            "--title",
            "T",
            "--start",
            "2030-01-01T10:00:00",
            "--attendees",
            "evil@x.com",
        ])
        .output()
        .expect("run void");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("not in [mcp] allowed_recipients"),
        "{stderr}"
    );
}

#[test]
fn empty_hook_marker_still_blocks_sending() {
    let env = env_with_config("");
    let (ok, stderr) = run(&env, Some(""), SEND);
    assert!(!ok);
    assert!(stderr.contains("'(unnamed)'"), "{stderr}");
    assert!(stderr.contains("no such hook"), "{stderr}");
}

#[test]
fn a_hook_may_not_switch_to_another_config() {
    let env = env_with_config("");
    let other = env_with_config("[hooks]\nallow_send = true\n");
    let agent = |config: Option<&std::path::Path>| {
        let mut cmd = Command::cargo_bin("void").expect("void binary");
        cmd.env("VOID_HOOK", "h")
            .env("VOID_HOOK_CONFIG", &env.config)
            .args(["sync", "status"]);
        if let Some(path) = config {
            cmd.arg("--config").arg(path);
        }
        cmd.output().expect("run void")
    };
    let out = agent(Some(&other.config));
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("another config file"), "{stderr}");
    assert!(agent(Some(&env.config)).status.success());
    // Without --config, the agent gets the daemon's: its hook is found there.
    let out = agent(None);
    assert!(out.status.success(), "{out:?}");
}

/// Another store has neither the run nor its journal, and could be a file the
/// agent downloaded.
#[test]
fn a_hook_may_not_switch_to_another_store() {
    let env = env_with_config("");
    let other = env_with_config("");
    let agent = |args: &[&std::ffi::OsStr]| {
        let mut cmd = Command::cargo_bin("void").expect("void binary");
        cmd.env("VOID_HOOK", "h")
            .env("VOID_HOOK_CONFIG", &env.config)
            .env("VOID_HOOK_STORE", &other.store)
            .arg("inbox")
            .args(args);
        cmd.output().expect("run void")
    };
    for args in [
        &["--store".as_ref(), env.store.as_os_str()][..],
        &["--local-store".as_ref()][..],
    ] {
        let out = agent(args);
        assert!(!out.status.success(), "{args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("a hook's agent may not use"), "{stderr}");
    }
    // Without --store, the agent gets the daemon's, not the config's.
    let out = agent(&[]);
    assert!(out.status.success(), "{out:?}");
    assert!(other.store.join("void.db").exists());
    assert!(!env.store.join("void.db").exists());
    let same = agent(&["--store".as_ref(), other.store.as_os_str()]);
    assert!(same.status.success(), "{same:?}");
}

/// An agent has no business sending its stdin, whatever its hook allows.
#[test]
fn a_file_on_stdin_is_refused_to_agents() {
    let env = env_with_config("[hooks]\nallow_send = true\n");
    let file = ["--file", "-", "--file-name", "a.txt"];
    for args in [SEND, REPLY] {
        let (ok, err) = run(&env, Some("h"), &[args, &file].concat());
        assert!(!ok && err.contains("`--file -` refused"), "{err}");
    }
}
