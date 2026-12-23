//! `void sync start --daemon` reports a child that fails to start (CLI-08).
//!
//! The configs used here make the child stop before it builds any
//! connector, so nothing touches the network and no daemon is left running.

use assert_cmd::Command;

fn run_daemon(config_body: &str) -> std::process::Output {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = dir.path().join("store");
    let config = dir.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[store]\npath = {:?}\n\n{config_body}",
            store.to_string_lossy()
        ),
    )
    .expect("write config");
    Command::cargo_bin("void")
        .expect("void binary")
        .env_remove("VOID_HOOK")
        .env_remove("VOID_MCP")
        .arg("--store")
        .arg(&store)
        .arg("--config")
        .arg(&config)
        .args(["sync", "--daemon"])
        .timeout(std::time::Duration::from_secs(60))
        .output()
        .expect("run void")
}

#[test]
fn daemon_without_connections_fails_with_the_childs_error() {
    let out = run_daemon("");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "must exit non-zero: {stderr}");
    assert!(stderr.contains("No connections configured"), "{stderr}");
    assert!(stderr.contains("failed to start"), "{stderr}");
    assert!(!stderr.contains("Sync daemon started"), "{stderr}");
}
