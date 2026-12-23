//! `void mcp` driven over stdio like a real MCP client (TC-03).
//!
//! Every case fails or answers before a connector is built: no network.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use serde_json::{json, Value};
use tempfile::TempDir;

const GUARD_MSG: &str = "disabled for agents started by a hook";

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    next_id: u64,
    dir: TempDir,
}

impl Mcp {
    fn start(config_body: &str, hook: Option<&str>) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = dir.path().join("store");
        std::fs::create_dir_all(&store).unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(
            &config,
            format!(
                "[store]\npath = {:?}\n\n{config_body}",
                store.to_string_lossy()
            ),
        )
        .unwrap();
        let mut cmd = Command::new(assert_cmd::cargo::cargo_bin("void"));
        cmd.env_remove("VOID_HOOK")
            .env_remove("VOID_HOOK_RUN")
            .env_remove("VOID_MCP")
            .arg("--store")
            .arg(&store)
            .arg("--config")
            .arg(&config)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(h) = hook {
            cmd.env("VOID_HOOK", h).env("VOID_HOOK_RUN", "run-1");
        }
        let mut child = cmd.spawn().expect("spawn void mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut mcp = Self {
            child,
            stdin,
            lines,
            next_id: 1,
            dir,
        };
        mcp.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "void-test", "version": "0" }
            }),
        );
        mcp.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        mcp
    }

    fn send(&mut self, msg: Value) {
        writeln!(self.stdin, "{msg}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        loop {
            let line = match self.lines.recv_timeout(Duration::from_secs(30)) {
                Ok(line) => line,
                Err(RecvTimeoutError::Timeout) => panic!("no answer to {method}"),
                Err(RecvTimeoutError::Disconnected) => panic!("void mcp exited during {method}"),
            };
            let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if msg["id"] == id {
                return msg;
            }
        }
    }

    /// Call a tool and return the JSON envelope it answered with.
    fn call(&mut self, name: &str, arguments: Value) -> Value {
        let resp = self.request(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        );
        let text = resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{name}: no text content in {resp}"));
        serde_json::from_str(text).unwrap_or_else(|_| panic!("{name}: not JSON: {text}"))
    }

    fn tools(&mut self) -> Vec<Value> {
        self.request("tools/list", json!({}))["result"]["tools"]
            .as_array()
            .cloned()
            .expect("tool list")
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn error_of(envelope: &Value) -> String {
    envelope["error"].as_str().unwrap_or_default().to_string()
}

/// Minimal arguments satisfying a tool's input schema.
fn dummy_args(tool: &Value) -> Value {
    let schema = &tool["inputSchema"];
    let mut args = serde_json::Map::new();
    for key in schema["required"].as_array().into_iter().flatten() {
        let key = key.as_str().unwrap();
        let ty = &schema["properties"][key]["type"];
        let value = match ty.as_str() {
            Some("array") => json!(["x"]),
            Some("boolean") => json!(false),
            Some("integer") | Some("number") => json!(1),
            _ => json!("x"),
        };
        args.insert(key.to_string(), value);
    }
    Value::Object(args)
}

/// A new outbound tool that forgets the guard fails here: every tool that
/// writes to the outside world (open-world, not read-only), except `run`
/// whose child applies the guard itself, is refused under a hook marker.
#[test]
fn every_outbound_tool_is_guarded_under_a_hook() {
    let mut mcp = Mcp::start("", Some("triage"));
    let outbound: Vec<Value> = mcp
        .tools()
        .into_iter()
        .filter(|t| {
            let a = &t["annotations"];
            a["openWorldHint"] == true && a["readOnlyHint"] == false && t["name"] != "run"
        })
        .collect();
    let names: Vec<&str> = outbound
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for expected in ["send", "reply", "forward", "edit"] {
        assert!(
            names.contains(&expected),
            "{expected} missing from {names:?}"
        );
    }
    for tool in &outbound {
        let name = tool["name"].as_str().unwrap();
        if name == "archive" || name == "unarchive" {
            // Archiving changes the user's own mailbox, not a recipient's.
            continue;
        }
        let envelope = mcp.call(name, dummy_args(tool));
        assert!(
            error_of(&envelope).contains(GUARD_MSG),
            "{name} not guarded: {envelope}"
        );
    }

    // The `run` child gets the marker too.
    let envelope = mcp.call(
        "run",
        json!({ "args": ["send", "--via", "gmail", "--to", "a@x.com", "--message", "hi"] }),
    );
    assert!(error_of(&envelope).contains(GUARD_MSG), "{envelope}");
}

#[test]
fn mcp_allow_list_applies_to_named_tools_and_run() {
    let mut mcp = Mcp::start("[mcp]\nallowed_recipients = [\"me@example.com\"]\n", None);
    let envelope = mcp.call(
        "send",
        json!({ "via": "gmail", "to": "evil@x.com", "message": "hi" }),
    );
    // No gmail connection: the lookup fails first, which is not a bypass;
    // with the recipient resolved the allow-list is what refuses.
    let err = error_of(&envelope);
    assert!(
        err.contains("allowed_recipients") || err.contains("No gmail connection"),
        "{envelope}"
    );
    let envelope = mcp.call("forward", json!({ "message_id": "m1", "to": "evil@x.com" }));
    assert!(
        error_of(&envelope).contains("not in [mcp] allowed_recipients"),
        "{envelope}"
    );
    let envelope = mcp.call(
        "run",
        json!({ "args": ["forward", "m1", "--to", "evil@x.com"] }),
    );
    assert!(
        error_of(&envelope).contains("not in [mcp] allowed_recipients"),
        "{envelope}"
    );
}

#[test]
fn run_refuses_daemon_control_and_writes_into_hooks() {
    let mut mcp = Mcp::start("", None);
    for args in [
        json!(["sync"]),
        json!(["sync", "--clear"]),
        json!(["update"]),
    ] {
        let envelope = mcp.call("run", json!({ "args": args }));
        assert!(!error_of(&envelope).is_empty(), "{args}: {envelope}");
    }
    let hook = mcp.dir.path().join("hooks").join("x.toml");
    let envelope = mcp.call(
        "run",
        json!({ "args": ["gmail", "attachment", "m", "a", "--out", hook.to_string_lossy()] }),
    );
    assert!(
        error_of(&envelope).contains("agents may not write"),
        "{envelope}"
    );
    assert!(!hook.exists());
}

#[test]
fn read_tools_answer_with_an_envelope() {
    let mut mcp = Mcp::start("", None);
    let envelope = mcp.call("inbox", json!({}));
    assert_eq!(envelope["error"], Value::Null, "{envelope}");
    assert!(envelope["data"].is_array(), "{envelope}");
    assert!(envelope["pagination"].is_object(), "{envelope}");

    let envelope = mcp.call("run", json!({ "args": ["hook", "list"] }));
    assert_eq!(envelope["error"], Value::Null, "{envelope}");
    assert!(envelope["data"].is_array(), "{envelope}");
}

/// Named tools, `run` and what `run` itself refuses all end in the journal.
#[test]
fn a_hook_run_journals_what_it_does_through_mcp() {
    use void_core::hooks::ActionOutcome as Outcome;
    let mut mcp = Mcp::start("", Some("triage"));
    mcp.call("inbox", json!({}));
    mcp.call("archive", json!({ "message_ids": ["m1"] }));
    mcp.call("forward", json!({ "message_id": "m1", "to": "a@x.com" }));
    mcp.call("run", json!({ "args": ["unsnooze", "m2"] }));
    mcp.call("run", json!({ "args": ["hook", "delete", "triage"] }));
    let hook = mcp.dir.path().join("hooks").join("x.toml");
    mcp.call(
        "run",
        json!({ "args": ["gmail", "attachment", "m", "a", "--out", hook.to_string_lossy()] }),
    );

    let db = void_core::db::Database::open(&mcp.dir.path().join("store").join("void.db")).unwrap();
    let rows = db.hook_actions("run-1").unwrap();
    let summary: Vec<_> = rows
        .iter()
        .map(|a| (a.action.as_str(), a.outcome))
        .collect();
    assert_eq!(
        summary,
        [
            ("archive", Outcome::Failed),
            ("forward", Outcome::Refused),
            ("unsnooze", Outcome::Failed),
            ("hook_delete", Outcome::Refused),
            ("download", Outcome::Refused),
        ],
        "{rows:?}"
    );
}
