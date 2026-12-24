//! `void mcp` driven over stdio like a real MCP client (TC-03).
//!
//! Every case fails or answers before a connector is built: no network.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use serde_json::{json, Value};
use tempfile::TempDir;
use void_core::test_fixtures::{make_conversation, make_message};

const GUARD_MSG: &str = "disabled for agents started by a hook";

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
    next_id: u64,
    dir: TempDir,
}

/// A hook file without permissions: void refuses everything to an agent whose
/// hook it cannot find.
fn write_hook(config: &std::path::Path, name: &str) {
    let hook = void_core::hooks::Hook::new(name, void_core::hooks::Trigger::new_message(None), "p");
    let dir = void_core::hooks::hooks_dir_for(config);
    void_core::hooks::create_hook(&dir, &hook, true).expect("write hook");
}

impl Mcp {
    /// Store the message `<connector>-m1`, received by the connection named
    /// `connection`.
    fn seed(&self, connector: &str, connection: &str) {
        let db = void_core::db::Database::open(&self.dir.path().join("store/void.db")).unwrap();
        let mut conv = make_conversation("c1", connection, "42");
        conv.id = format!("{connector}-c1");
        conv.connector = connector.into();
        db.upsert_conversation(&conv).unwrap();
        let mut msg = make_message(&format!("{connector}-m1"), &conv.id, connection, "hi", 1);
        msg.connector = connector.into();
        db.upsert_message(&msg).unwrap();
    }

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
            .env_remove("VOID_HOOK_CONFIG")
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
            write_hook(&config, h);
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
    for expected in ["send", "reply", "forward", "edit", "delete"] {
        assert!(
            names.contains(&expected),
            "{expected} missing from {names:?}"
        );
    }
    for tool in &outbound {
        let name = tool["name"].as_str().unwrap();
        if ["archive", "unarchive", "react", "read", "unread"].contains(&name) {
            // Archiving changes the user's own mailbox, not a recipient's; a
            // reaction or a read mark carries no content (the hook's permissions
            // apply).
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
/// The search tool takes the filters of `void search`.
#[test]
fn search_tool_filters_like_the_command() {
    use void_core::models::ConversationKind;
    use void_core::test_fixtures::{make_conversation_named, make_message_with_sender};

    let mut mcp = Mcp::start("", None);
    let db = void_core::db::Database::open(&mcp.dir.path().join("store/void.db")).unwrap();
    db.upsert_conversation(&make_conversation_named(
        "c1",
        "C1",
        "general",
        ConversationKind::Channel,
    ))
    .unwrap();
    for (id, sender, archived, ts) in [("m1", "a@x.com", false, 1), ("m2", "b@x.com", true, 2)] {
        let mut m = make_message_with_sender(id, "c1", sender, "see https://x.com now", ts);
        m.is_archived = archived;
        db.upsert_message(&m).unwrap();
    }
    for (args, expected) in [
        (json!({ "from": "a@x.com" }), &["m1"][..]),
        (
            json!({ "query": "se", "prefix": true, "archived": true }),
            &["m2"],
        ),
        (
            json!({ "has": ["link"], "kind": "channel", "sort": "date" }),
            &["m2", "m1"],
        ),
        (
            json!({ "inbox": true, "conversation": "c1", "until": "10" }),
            &["m1"],
        ),
    ] {
        let found = mcp.call("search", args.clone());
        let ids: Vec<&str> = found["data"]
            .as_array()
            .unwrap_or_else(|| panic!("{args}: {found}"))
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, expected, "{args}");
        assert_eq!(found["pagination"]["total_elements"], expected.len());
    }
    for (args, message) in [
        (json!({}), "nothing to search for"),
        (json!({ "archived": true, "inbox": true }), "together"),
        (json!({ "query": "x", "since": "garbage" }), "--since"),
    ] {
        let error = error_of(&mcp.call("search", args));
        assert!(error.contains(message), "{error}");
    }
}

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

#[test]
fn permissions_apply_to_mcp_tools_and_follow_the_hook_file() {
    let mut mcp = Mcp::start("", Some("triage"));
    let set = |mcp: &Mcp, permissions: &str| {
        let hooks = mcp.dir.path().join("hooks");
        let mut hook = void_core::hooks::find_hook(&hooks, "triage").unwrap();
        hook.permissions = toml::from_str(permissions).unwrap();
        void_core::hooks::replace_hook(&hooks, "triage", &hook).unwrap();
    };
    assert_eq!(error_of(&mcp.call("contacts", json!({}))), "");

    set(&mcp, "commands = [\"inbox\"]");
    assert_eq!(error_of(&mcp.call("inbox", json!({}))), "");
    let read = json!({});
    for (tool, args) in [
        ("contacts", read.clone()),
        ("me", read.clone()),
        ("conversations", read.clone()),
        ("channels", read.clone()),
        ("calendar", read.clone()),
        ("slack_saved", read.clone()),
        ("health", read.clone()),
        ("messages", json!({ "target": "c1" })),
        ("search", json!({ "query": "x" })),
        ("archive", json!({ "message_ids": ["m1"] })),
        ("unarchive", json!({ "message_ids": ["m1"] })),
        ("read", json!({ "ids": ["m1"] })),
        ("unread", json!({ "ids": ["m1"] })),
        ("mute", json!({ "targets": ["c1"] })),
        ("run", json!({ "args": ["message", "m1"] })),
    ] {
        let envelope = mcp.call(tool, args);
        let error = error_of(&envelope);
        assert!(error.contains("lacks the permission"), "{tool}: {envelope}");
        assert!(error.contains("'triage'"), "{tool}: {envelope}");
    }

    // A hook that disappears loses everything.
    std::fs::remove_file(mcp.dir.path().join("hooks").join("triage.toml")).unwrap();
    let error = error_of(&mcp.call("inbox", json!({})));
    assert!(error.contains("no such hook"), "{error}");
}

#[test]
fn react_edit_and_delete_have_the_errors_of_the_command() {
    use void_core::test_fixtures::{make_conversation, make_message};
    let mut mcp = Mcp::start("[[connections]]\nid = \"im\"\ntype = \"imessage\"\n", None);
    let db = void_core::db::Database::open(&mcp.dir.path().join("store").join("void.db")).unwrap();
    let mut conversation = make_conversation("c1", "im", "C1");
    conversation.connector = "imessage".into();
    db.upsert_conversation(&conversation).unwrap();
    let mut message = make_message("m1", "c1", "im", "hi", 1_700_000_000);
    message.connector = "imessage".into();
    db.upsert_message(&message).unwrap();

    let named = mcp.call("react", json!({ "message_id": "m1", "emoji": "eyes" }));
    assert!(
        error_of(&named).contains("iMessage cannot send reactions"),
        "{named}"
    );
    let run = mcp.call("run", json!({ "args": ["react", "m1", "--remove"] }));
    assert!(error_of(&run).contains("cannot send reactions"), "{run}");

    let edit = mcp.call("edit", json!({ "message_id": "m1", "message": "x" }));
    assert!(error_of(&edit).contains("cannot edit iMessage"), "{edit}");
    let delete = mcp.call("delete", json!({ "message_id": "m1" }));
    assert!(
        error_of(&delete).contains("cannot delete iMessage"),
        "{delete}"
    );
}

/// What clap refuses on the command line, the named tools refuse too: they
/// kept one of the two and ignored the other.
#[test]
fn contradictory_parameters_are_refused() {
    let mut mcp = Mcp::start("", None);
    for (tool, args, expected) in [
        (
            "archive",
            json!({ "message_ids": ["m1"], "before": "2026-12-01" }),
            "--before cannot be combined",
        ),
        (
            "archive",
            json!({ "message_ids": ["m1"], "connector": "slack" }),
            "--connector requires --before",
        ),
        (
            "send",
            json!({ "via": "gmail", "to": "a@x.com", "conversation": "c1", "message": "x" }),
            "--to cannot be combined",
        ),
        (
            "send",
            json!({ "via": "gmail", "to": "a@x.com", "signature_from": "b@x.com", "message": "x" }),
            "--signature-from requires --signature",
        ),
        (
            "reply",
            json!({ "message_id": "m1", "signature_from": "b@x.com", "message": "x" }),
            "--signature-from requires --signature",
        ),
        (
            "forward",
            json!({ "message_id": "m1", "to": "a@x.com", "signature_from": "b@x.com" }),
            "--signature-from requires --signature",
        ),
    ] {
        let envelope = mcp.call(tool, args.clone());
        assert!(
            error_of(&envelope).contains(expected),
            "{tool} {args}: {envelope}"
        );
    }
}

/// A Telegram forward has no room for a note: the tool said it was sent.
#[test]
fn forward_refuses_a_comment_telegram_would_drop() {
    let mut mcp = Mcp::start("[[connections]]\nid = \"tg\"\ntype = \"telegram\"\n", None);
    mcp.seed("telegram", "tg");
    let envelope = mcp.call(
        "forward",
        json!({ "message_id": "telegram-m1", "to": "42", "comment": "please review" }),
    );
    let error = error_of(&envelope);
    assert!(error.contains("cannot carry a comment"), "{envelope}");
}

/// Options only an email has are refused before anything is sent elsewhere.
#[test]
fn gmail_options_are_refused_on_other_services() {
    let mut mcp = Mcp::start("[[connections]]\nid = \"tg\"\ntype = \"telegram\"\n", None);
    mcp.seed("telegram", "tg");
    let base = |tool: &str| match tool {
        "send" => json!({ "via": "telegram", "to": "42", "message": "x" }),
        "reply" => json!({ "message_id": "telegram-m1", "message": "x" }),
        _ => json!({ "message_id": "telegram-m1", "to": "42" }),
    };
    for (tool, option, value) in [
        ("send", "subject", json!("S")),
        ("send", "cc", json!("bob@x.com")),
        ("send", "bcc", json!("bob@x.com")),
        ("send", "signature", json!(true)),
        ("reply", "cc", json!("bob@x.com")),
        ("reply", "signature", json!(true)),
        ("forward", "bcc", json!("bob@x.com")),
        ("forward", "signature", json!(true)),
    ] {
        let mut args = base(tool);
        args[option] = value;
        let expected = format!("--{option} is only supported for Gmail, not for Telegram");
        let envelope = mcp.call(tool, args);
        assert_eq!(error_of(&envelope), expected, "{tool}");
    }
}

/// A batch that failed in part keeps its rows through `run` too.
#[test]
fn run_returns_the_rows_of_a_partial_failure() {
    let mut mcp = Mcp::start("", None);
    mcp.seed("slack", "s");
    let envelope = mcp.call("run", json!({ "args": ["message", "slack-m1", "nope"] }));
    assert_eq!(envelope["error"], "1 of 2 item(s) failed", "{envelope}");
    assert_eq!(envelope["data"][0]["id"], "slack-m1");
    assert_eq!(envelope["data"][1]["message_id"], "nope");
    // Any other failure is a plain error.
    let envelope = mcp.call("run", json!({ "args": ["messages", "nope"] }));
    assert!(envelope["data"].is_null() && error_of(&envelope).contains("not found"));
}

/// As `void mute`: an unknown target changes nothing for the others.
#[test]
fn mute_changes_nothing_when_a_target_is_unknown() {
    let mut mcp = Mcp::start("[[connections]]\nid = \"s\"\ntype = \"slack\"\n", None);
    mcp.seed("slack", "s");
    let config = mcp.dir.path().join("config.toml");
    let envelope = mcp.call("mute", json!({ "targets": ["slack-c1", "nope"] }));
    assert!(
        error_of(&envelope).contains("\"nope\": nothing was changed"),
        "{envelope}"
    );
    let muted = |c: &std::path::Path| std::fs::read_to_string(c).unwrap().contains("ignore_");
    assert!(!muted(&config));
    let envelope = mcp.call("mute", json!({ "targets": ["slack-c1"] }));
    assert_eq!(envelope["data"][0]["is_muted"], true, "{envelope}");
    assert!(muted(&config));
}

#[test]
fn health_reports_every_connection_in_the_order_of_the_config() {
    // Neither can be built: no request is made.
    let mut mcp = Mcp::start(
        "[[connections]]\nid = \"b\"\ntype = \"ntfy\"\n\n\
         [[connections]]\nid = \"a\"\ntype = \"linkedin\"\n",
        None,
    );
    let envelope = mcp.call("health", json!({}));
    for (i, id) in ["b", "a"].into_iter().enumerate() {
        let row = &envelope["data"][i];
        assert_eq!(row["connection_id"], id, "{envelope}");
        assert_eq!(row["ok"], false);
        let message = row["message"].as_str().unwrap();
        assert!(message.starts_with("ERROR BUILDING: "), "{message}");
    }
}

#[test]
fn messages_takes_the_options_of_the_command() {
    use void_core::test_fixtures::{make_conversation, make_message};
    let mut mcp = Mcp::start("", None);
    let db = void_core::db::Database::open(&mcp.dir.path().join("store").join("void.db")).unwrap();
    db.upsert_conversation(&make_conversation("c1", "work", "C1"))
        .unwrap();
    for i in 1..=5 {
        let id = format!("m{i}");
        db.upsert_message(&make_message(&id, "c1", "work", "hi", 1_700_000_000 + i))
            .unwrap();
    }
    let newest = mcp.call(
        "messages",
        json!({ "target": "c1", "order": "desc", "size": 1 }),
    );
    assert_eq!(newest["data"][0]["id"], "m5", "{newest}");
    let around = mcp.call("messages", json!({ "around": "m3", "size": 2 }));
    assert_eq!(around["data"].as_array().unwrap().len(), 3, "{around}");
    // What the parser of the command line refuses.
    for bad in [
        json!({}),
        json!({ "before": "m1", "after": "m2" }),
        json!({ "before": "m1", "page": 2 }),
        json!({ "target": "c1", "live": true }),
        json!({ "target": "c1", "thread": "m1" }),
    ] {
        assert_ne!(error_of(&mcp.call("messages", bad.clone())), "", "{bad}");
    }
}
