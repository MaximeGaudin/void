//! "Is the sync daemon running?" is answered by the store's advisory lock,
//! not by the existence of the `LOCK` file or a process-table lookup.
//!
//! No daemon is started: the test process itself holds (or leaves) the lock.

use assert_cmd::Command;
use tempfile::TempDir;

struct Env {
    _dir: TempDir,
    store: std::path::PathBuf,
    config: std::path::PathBuf,
}

fn env() -> Env {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = dir.path().join("store");
    std::fs::create_dir_all(&store).expect("store dir");
    let config = dir.path().join("config.toml");
    let toml = format!(
        "[store]\npath = {:?}\n\n[[connections]]\nid = \"hn\"\ntype = \"hackernews\"\n",
        store.to_string_lossy()
    );
    std::fs::write(&config, toml).expect("write config");
    Env {
        _dir: dir,
        store,
        config,
    }
}

fn void(env: &Env, args: &[&str]) -> (String, String) {
    let out = Command::cargo_bin("void")
        .expect("void binary")
        .env_remove("VOID_HOOK")
        .env_remove("VOID_MCP")
        .arg("--store")
        .arg(&env.store)
        .arg("--config")
        .arg(&env.config)
        .args(args)
        .output()
        .expect("run void");
    assert!(out.status.success(), "void {args:?} failed: {out:?}");
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn sync_status(env: &Env) -> serde_json::Value {
    let (stdout, _) = void(env, &["sync", "--status"]);
    serde_json::from_str::<serde_json::Value>(&stdout).expect("status json")["data"]["daemon"]
        .clone()
}

#[test]
fn leftover_lock_file_is_not_a_running_daemon() {
    let env = env();
    // A crashed daemon's file, naming a live process (this test): the old
    // PID check would call that "running", and --stop would signal it.
    std::fs::write(
        env.store.join("LOCK"),
        format!("pid={}", std::process::id()),
    )
    .unwrap();

    assert_eq!(sync_status(&env)["running"], false);
    let (_, stderr) = void(&env, &[]);
    assert!(stderr.contains("sync stopped"), "{stderr}");
    let (_, stderr) = void(&env, &["sync", "--stop"]);
    assert!(stderr.contains("No sync daemon is running"), "{stderr}");
}

#[test]
fn held_lock_is_a_running_daemon() {
    let env = env();
    let _lock = void_core::sync::FileLock::acquire(&env.store.join("LOCK")).unwrap();

    let daemon = sync_status(&env);
    assert_eq!(daemon["running"], true);
    assert_eq!(daemon["pid"], std::process::id());
    let (_, stderr) = void(&env, &[]);
    assert!(stderr.contains("sync running"), "{stderr}");
}
