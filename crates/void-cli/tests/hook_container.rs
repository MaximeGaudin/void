//! `[runner] type = "container"`: what a hook's agent can and cannot reach.
//!
//! The tests that start containers are ignored by default: they need Docker
//! (or `VOID_TEST_RUNTIME`) and download the base images of the test image.
//! Run them with
//!
//! ```bash
//! cargo test -p void-cli --test hook_container -- --ignored
//! ```

mod common;

use common::SeededStore;
use predicates::prelude::*;

fn create(sb: &SeededStore, name: &str, prompt: &str, args: &[&str]) {
    sb.cmd()
        .args(["hook", "create", "--name", name, "--prompt", prompt])
        .args(["--trigger", "schedule", "--cron", "0 0 1 1 *"])
        .args(["--runner", "container", "--agent", "/agent"])
        .args(args)
        .assert()
        .success();
}

fn last_run(sb: &SeededStore) -> serde_json::Value {
    let log = |args: &[&str]| {
        let out = sb.cmd().args(["hook", "log"]).args(args).output().unwrap();
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["data"].take()
    };
    let id = log(&["-n", "1"])[0]["id"].to_string();
    log(&["--id", &id])
}

#[test]
fn without_a_runtime_the_hook_fails_and_nothing_runs_on_the_host() {
    let sb = SeededStore::new();
    let missing = sb.dir().join("docker");
    let missing = missing.to_str().unwrap();
    create(&sb, "boxed", "p", &["--image", "x", "--runtime", missing]);
    sb.cmd()
        .args(["hook", "test", "boxed"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("runs in a container"))
        .stderr(predicate::str::contains("not found"));
    let run = last_run(&sb);
    assert_eq!(run["status"], "failed");
    assert!(run["error"].as_str().unwrap().contains(missing));
}

#[test]
fn options_of_a_container_need_the_container_runner() {
    let sb = SeededStore::new();
    let create = |args: &[&str]| {
        sb.cmd()
            .args(["hook", "create", "--name", "h", "--prompt", "p"])
            .args(["--trigger", "new_message"])
            .args(args)
            .assert()
    };
    create(&["--image", "x"])
        .failure()
        .stderr(predicate::str::contains("--runner container"));
    create(&["--runner", "container"])
        .failure()
        .stderr(predicate::str::contains("--image"));
    create(&["--runner", "container", "--image", "x"]).success();

    let edit = |args: &[&str]| {
        let out = sb.cmd().args(["hook", "edit", "h"]).args(args).output();
        let out = out.unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["data"]["runner"].take()
    };
    let runner = edit(&["--allow-host", "a.com", "--pass-env", "KEY"]);
    let expected = serde_json::json!({
        "type": "container", "image": "x", "network": ["a.com"], "env": ["KEY"], "memory": "1g",
    });
    assert_eq!(runner, expected);
    assert_eq!(edit(&["--max-turns", "5"]), expected);
    assert!(edit(&["--runner", "host"]).is_null());
}

/// The arguments of a container's command never name a file of the host, nor
/// reach the commands that act on void itself.
#[test]
fn commands_from_a_container_are_checked() {
    let sb = SeededStore::new();
    create(&sb, "boxed", "p", &["--image", "x"]);
    let run = |args: &[&str]| {
        sb.cmd()
            .env("VOID_HOOK", "boxed")
            .env("VOID_HOOK_CONTAINER", "1")
            .args(args)
            .assert()
    };
    run(&["inbox"]).success();
    for args in [
        &["download", "m1", "--out", "/tmp/x"][..],
        &["gmail", "draft", "create", "--to", "a@example.com"][..],
        &["setup"][..],
        &["hook", "delete", "boxed"][..],
        &["sync", "stop"][..],
        &["mcp"][..],
    ] {
        let args: Vec<&str> = match args[0] {
            "gmail" => [args, &["--subject", "s", "--message", "b", "--file", "/x"]].concat(),
            _ => args.to_vec(),
        };
        run(&args).failure().stdout("");
    }
}

#[cfg(unix)]
mod containers {
    use super::*;
    use std::process::Command;
    use std::time::{Duration, Instant};

    /// The prompt is a shell script; its output is the run's result.
    const AGENT: &str = r#"#!/bin/sh
out=$(sh 2>&1 | sed 's/\\/\\\\/g; s/"/\\"/g' | tr '\t\r' '  ' | awk '{ printf "%s\\n", $0 }')
printf '{"type":"result","is_error":false,"result":"%s"}\n' "$out"
"#;

    const DOCKERFILE: &str = r#"
FROM rust:1.99.1-alpine3.24 AS client
COPY client /client
RUN cargo build --release --manifest-path /client/Cargo.toml
FROM alpine:3.24 AS bare
FROM bare
COPY --from=client /client/target/release/void-hook-client /usr/local/bin/void
COPY --chmod=755 agent /agent
"#;

    fn runtime() -> String {
        std::env::var("VOID_TEST_RUNTIME").unwrap_or_else(|_| "docker".into())
    }

    fn docker(args: &[&str]) -> String {
        let out = Command::new(runtime()).args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    /// The test image, removed at the end.
    struct Image(String);

    impl Image {
        /// `bare` has no `void`.
        fn build(bare: bool) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let client = concat!(env!("CARGO_MANIFEST_DIR"), "/../void-hook-client");
            let copy = Command::new("cp")
                .args(["-R", client])
                .arg(dir.path().join("client"))
                .status();
            assert!(copy.unwrap().success());
            std::fs::write(dir.path().join("agent"), AGENT).unwrap();
            std::fs::write(dir.path().join("Dockerfile"), DOCKERFILE).unwrap();
            let image = Self(format!("void-hook-test:{}-{bare}", std::process::id()));
            let mut args = vec!["build", "--quiet", "--tag", &image.0];
            if bare {
                args.extend(["--target", "bare"]);
            }
            args.push(dir.path().to_str().unwrap());
            docker(&args);
            image
        }

        /// Containers of this image that exist, by name.
        fn containers(&self) -> Vec<String> {
            let filter = format!("ancestor={}", self.0);
            let names = docker(&["ps", "-a", "--filter", &filter, "--format", "{{.Names}}"]);
            names.lines().map(String::from).collect()
        }
    }

    impl Drop for Image {
        fn drop(&mut self) {
            for container in self.containers() {
                let _ = Command::new(runtime())
                    .args(["rm", "-f", &container])
                    .output();
            }
            let _ = Command::new(runtime())
                .args(["rmi", "-f", &self.0])
                .output();
        }
    }

    fn volume_exists(run: &serde_json::Value) -> bool {
        let name = format!("void-hook-{}", run["run_id"].as_str().unwrap());
        let filter = format!("name={name}");
        !docker(&["volume", "ls", "--quiet", "--filter", &filter])
            .trim()
            .is_empty()
    }

    fn wait_for(what: &str, condition: impl Fn() -> bool) {
        let start = Instant::now();
        while !condition() {
            assert!(start.elapsed() < Duration::from_secs(30), "timeout: {what}");
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    #[test]
    #[ignore = "needs Docker and the network"]
    fn the_agent_only_reaches_void_and_the_listed_hosts() {
        let image = Image::build(false);
        isolation(&image);
        permissions_apply(&image);
        failures_leave_nothing(&image);
        a_timeout_removes_every_process(&image);
        leftovers_of_a_crash_are_removed(&image);
        assert!(image.containers().is_empty(), "{:?}", image.containers());
    }

    fn isolation(image: &Image) {
        let sb = SeededStore::new();
        let host_file = sb.dir().join("config.toml");
        let host_file = host_file.to_str().unwrap();
        let home = std::env::var("HOME").unwrap();
        let script = format!(
            r#"
no() {{ name=$1; shift; if "$@" >/tmp/out 2>&1; then echo "$name: REACHED"; else echo "$name: refused"; fi; }}
connect() {{ printf 'CONNECT %s HTTP/1.1\r\n\r\n' "$1" | nc -w 5 127.0.0.1 "${{HTTPS_PROXY##*:}}" | head -n 1; }}
no host-file cat '{host_file}'
no host-ssh ls '{home}/.ssh'
no own-ssh ls ~/.ssh
no store ls '{store}'
no root-disk touch /x
no sockets touch /run/void/x
no dns nslookup example.com
no direct-ip nc -w 2 1.1.1.1 443
no host-name nc -w 2 host.docker.internal 22
no runtime-socket ls /var/run/docker.sock
echo "uid: $(id -u) interfaces: $(ls /sys/class/net | xargs)"
echo "unlisted: $(connect evil.example.com:443)"
echo "unlisted-port: $(connect example.com:80)"
echo "unlisted-ip: $(connect 1.1.1.1:443)"
echo "listed: $(connect example.com:443)"
echo "secret: $VOIDTEST_SECRET ${{#VOIDTEST_SECRET}}"
echo "hook variables: $(env | grep -c '^VOID_HOOK=')"
void inbox | grep -o ZEBRAFISH
no other-store void --store /tmp/s inbox
no other-config void --config=/tmp/c inbox
no host-out void download m1 --out /tmp/x
no host-upload void send --via slack --to a --message m --file /etc/passwd
no send void send --via slack --to a --message m
no other-token env VOID_HOOK_TOKEN=x void inbox
no setup void setup
no hooks void hook delete boxed
void archive m1 >/dev/null 2>&1; echo "archived: $? $(void inbox | grep -c ZEBRAFISH)"
"#,
            store = sb.dir().join("store").display(),
        );
        create(
            &sb,
            "boxed",
            &script,
            &["--image", &image.0, "--runtime", &runtime()],
        );
        let args = [
            "--allow-host",
            "Example.com",
            "--pass-env",
            "VOIDTEST_SECRET",
        ];
        let edit = sb.cmd().args(["hook", "edit", "boxed"]).args(args).ok();
        edit.unwrap();
        let out = sb
            .cmd()
            .env("VOIDTEST_SECRET", "correct-horse-battery")
            .args(["hook", "test", "boxed"])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "{out:?}");
        let lines: Vec<&str> = text.trim().lines().collect();
        let expected = [
            "host-file: refused",
            "host-ssh: refused",
            "own-ssh: refused",
            "store: refused",
            "root-disk: refused",
            "sockets: refused",
            "dns: refused",
            "direct-ip: refused",
            "host-name: refused",
            "runtime-socket: refused",
            "uid: 65532 interfaces: lo",
            "unlisted: HTTP/1.1 403 Forbidden",
            "unlisted-port: HTTP/1.1 403 Forbidden",
            "unlisted-ip: HTTP/1.1 403 Forbidden",
            "listed: HTTP/1.1 200 Connection established",
            "secret: [VOIDTEST_SECRET] 21",
            "hook variables: 0",
            "ZEBRAFISH",
            "other-store: refused",
            "other-config: refused",
            "host-out: refused",
            "host-upload: refused",
            "send: refused",
            "other-token: refused",
            "setup: refused",
            "hooks: refused",
            "archived: 1 0", // no Slack account to archive it on: exit code 1
        ];
        let trimmed: Vec<&str> = lines.iter().map(|l| l.trim()).collect();
        assert_eq!(
            trimmed,
            expected,
            "{text}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );

        let run = last_run(&sb);
        assert_eq!(run["status"], "success");
        assert!(!run.to_string().contains("correct-horse-battery"));
        let of = |action: &str, outcome: &str| {
            let actions = run["actions"].as_array().unwrap().iter();
            actions
                .filter(|a| a["action"] == action && a["outcome"] == outcome)
                .count()
        };
        assert_eq!(of("send", "refused"), 2, "{run:#}");
        assert_eq!(of("archive", "done"), 1, "{run:#}");
        assert!(!volume_exists(&run));
    }

    /// The hook's permissions apply, whatever the agent does to its
    /// environment.
    fn permissions_apply(image: &Image) {
        let sb = SeededStore::new();
        let script = r#"
no() { name=$1; shift; if "$@" >/dev/null 2>/tmp/e; then echo "$name: done"; else echo "$name: $(grep -o "hook 'limited'" /tmp/e | head -n 1)"; fi; }
no inbox void inbox
no contacts void contacts
no unset env -u VOID_HOOK VOID_HOOK=other void contacts
"#;
        let args = ["--image", &image.0, "--allow-command", "inbox"];
        create(&sb, "limited", script, &args);
        sb.cmd()
            .args(["hook", "test", "limited"])
            .assert()
            .success()
            .stdout("inbox: done\ncontacts: hook 'limited'\nunset: hook 'limited'\n\n");
        let actions = last_run(&sb)["actions"].take();
        assert_eq!(actions.as_array().unwrap().len(), 2, "{actions:#}");
    }

    fn failures_leave_nothing(image: &Image) {
        let sb = SeededStore::new();
        let fails = |name: &str, args: &[&str], error: &str| {
            create(&sb, name, "echo ran", args);
            sb.cmd()
                .args(["hook", "test", name])
                .assert()
                .failure()
                .stdout("")
                .stderr(predicate::str::contains(error));
            assert_eq!(last_run(&sb)["status"], "failed");
            assert!(!volume_exists(&last_run(&sb)));
        };
        let missing = "void-hook-test:does-not-exist";
        fails("no-image", &["--image", missing], missing);
        fails(
            "no-variable",
            &["--image", &image.0, "--pass-env", "VOIDTEST_UNSET"],
            "VOIDTEST_UNSET",
        );
        let bare = Image::build(true);
        fails("no-client", &["--image", &bare.0], "void-hook-client");
    }

    fn a_timeout_removes_every_process(image: &Image) {
        let sb = SeededStore::new();
        let script = "setsid sleep 300 & nohup sleep 300 & sleep 300";
        let args = ["--image", &image.0, "--timeout-secs", "3"];
        create(&sb, "slow", script, &args);
        let start = Instant::now();
        sb.cmd()
            .args(["hook", "test", "slow"])
            .assert()
            .failure()
            .stderr(predicate::str::contains("timed out after 3s"));
        assert!(start.elapsed() < Duration::from_secs(25));
        assert_eq!(last_run(&sb)["status"], "timeout");
        assert!(!volume_exists(&last_run(&sb)));
        assert!(image.containers().is_empty(), "{:?}", image.containers());
    }

    fn leftovers_of_a_crash_are_removed(image: &Image) {
        let sb = SeededStore::new();
        create(&sb, "crash", "sleep 300", &["--image", &image.0]);
        let start = || {
            let before = image.containers().len();
            let void = Command::new("sh")
                .arg("-c")
                .arg(format!("exec {} hook test crash", sb.shell_command()))
                .spawn()
                .unwrap();
            wait_for("two more running containers", || {
                let filter = format!("ancestor={}", image.0);
                let running = docker(&["ps", "--quiet", "--filter", &filter]);
                running.lines().count() == before + 2
            });
            void
        };
        let mut crashed = start();
        crashed.kill().unwrap();
        crashed.wait().unwrap();
        wait_for("the gateway to end with void", || {
            image.containers().len() == 1
        });
        let leftover = image.containers();
        let mut alive = start();

        let mut hook =
            void_core::hooks::Hook::new("crash", void_core::hooks::Trigger::new_message(None), "p");
        let mut runner = void_core::hooks::ContainerRunner::new(&image.0);
        runner.runtime = Some(runtime());
        hook.runner = void_core::hooks::Runner::Container(runner);
        tokio::runtime::Runtime::new().unwrap().block_on(
            void_core::hooks::remove_leftover_containers(&[hook], |_| false),
        );
        let left = image.containers();
        assert_eq!(left.len(), 2, "the other run goes on: {left:?}");
        assert!(!left.contains(&leftover[0]));

        // Ctrl+C.
        let pid = alive.id().to_string();
        Command::new("kill").args(["-INT", &pid]).status().unwrap();
        let start = Instant::now();
        alive.wait().unwrap();
        // The daemon gives its hooks 5 seconds when it stops.
        let elapsed = start.elapsed();
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
        println!("interrupted and removed in {elapsed:?}");
        assert!(image.containers().is_empty(), "{:?}", image.containers());
        assert_eq!(last_run(&sb)["status"], "interrupted");
    }
}
