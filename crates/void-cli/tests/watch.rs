//! `void watch` end to end: a client reads its lines while other processes
//! write to the store.

mod common;

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use common::SeededStore;
use serde_json::Value;
use void_core::db::Database;
use void_core::test_fixtures::make_message_with_sender;

/// Longest wait for a line that has to come, on a busy machine.
const PATIENCE: Duration = Duration::from_secs(20);

struct Watch {
    child: Child,
    lines: Receiver<Value>,
}

fn command(sb: &SeededStore, args: &[&str]) -> Command {
    let dir = sb.dir();
    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin("void"));
    cmd.arg("--store")
        .arg(dir.join("store"))
        .arg("--config")
        .arg(dir.join("config.toml"))
        .args(args)
        .env_remove("VOID_HOOK")
        .env_remove("VOID_HOOK_CONFIG")
        .env_remove("VOID_MCP");
    cmd
}

impl Watch {
    fn start(sb: &SeededStore, args: &[&str]) -> Self {
        let mut child = command(sb, &[&["watch"], args].concat())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                let line = serde_json::from_str(&line).expect("one JSON object per line");
                if tx.send(line).is_err() {
                    return;
                }
            }
        });
        Self { child, lines }
    }

    fn next(&self) -> Value {
        self.lines.recv_timeout(PATIENCE).expect("a line")
    }

    /// The next line that is not a ping.
    fn change(&self) -> Value {
        loop {
            let line = self.next();
            if line["type"] != "ping" {
                return line;
            }
        }
    }

    fn quiet(&self) -> bool {
        self.lines.recv_timeout(Duration::from_millis(800)) == Err(RecvTimeoutError::Timeout)
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn store_message(db: &Database, id: &str) {
    let msg = make_message_with_sender(id, "c-dm", "alice@example.com", "hello", 1_700_000_300);
    db.upsert_message(&msg).unwrap();
}

#[test]
fn changes_show_within_a_second() {
    let sb = SeededStore::new();
    sb.append_config("[[connections]]\nid = \"test-slack\"\ntype = \"hackernews\"\n");
    let db = sb.db();
    let watch = Watch::start(&sb, &[]);
    let ready = watch.next();
    assert_eq!(ready["type"], "ping");
    assert_eq!(ready["seq"], db.last_change().unwrap());

    let mut fastest = PATIENCE;
    for n in 0..5 {
        let start = Instant::now();
        store_message(&db, &format!("new{n}"));
        let line = watch.change();
        fastest = fastest.min(start.elapsed());
        assert_eq!(line["type"], "message.new");
        assert_eq!(line["message_id"], format!("new{n}"));
        assert_eq!(line["conversation_id"], "c-dm");
        assert_eq!(line["connector"], "slack");
        assert_eq!(line["connection_id"], "test-slack");
        assert!(line.get("message").is_none());
    }
    assert!(fastest < Duration::from_secs(1), "{fastest:?}");

    // Another void command.
    let status = command(&sb, &["mute", "c-chan"])
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    let line = watch.change();
    assert_eq!(line["type"], "conversation.updated");
    assert_eq!(line["conversation_id"], "c-chan");
}

#[test]
fn a_restart_neither_loses_nor_repeats() {
    const TOTAL: usize = 1_300;
    let sb = SeededStore::new();
    let mut since = sb.db().last_change().unwrap();
    let path = sb.dir().join("store").join("void.db");
    let writer = std::thread::spawn(move || {
        let db = Database::open(&path).unwrap();
        // More than one batch to replay, then one by one.
        let msgs: Vec<_> = (0..TOTAL - 100)
            .map(|n| make_message_with_sender(&format!("w{n}"), "c-dm", "a", "x", 1))
            .collect();
        db.upsert_messages(&msgs).unwrap();
        for n in TOTAL - 100..TOTAL {
            store_message(&db, &format!("w{n}"));
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let mut seen = Vec::new();
    while seen.len() < TOTAL {
        let watch = Watch::start(&sb, &["--since", &since.to_string()]);
        // Killed in the middle, at no particular moment.
        for _ in 0..450.min(TOTAL - seen.len()) {
            let line = watch.change();
            assert_eq!(line["type"], "message.new", "{line}");
            assert!(line["seq"].as_i64().unwrap() > since);
            since = line["seq"].as_i64().unwrap();
            seen.push(line["message_id"].as_str().unwrap().to_string());
        }
    }
    writer.join().unwrap();
    let expected: Vec<_> = (0..TOTAL).map(|n| format!("w{n}")).collect();
    assert_eq!(seen, expected);
}

#[test]
fn a_position_that_is_not_kept_is_a_reset() {
    let sb = SeededStore::new();
    let db = sb.db();
    for since in ["0", "1841", "9007199254740991"] {
        let watch = Watch::start(&sb, &["--since", since]);
        assert_eq!(watch.next()["type"], "ping");
        let reset = watch.next();
        assert_eq!(reset["type"], "reset", "{since}");
        assert_eq!(reset["seq"], db.last_change().unwrap());
        store_message(&db, &format!("after-{since}"));
        assert_eq!(watch.change()["message_id"], format!("after-{since}"));
    }
}

#[test]
fn full_messages_say_who_is_mentioned_and_what_is_read() {
    let sb = SeededStore::new();
    let db = sb.db();
    db.set_unread_count("c-dm", 0).unwrap();
    let start = db.last_change().unwrap().to_string();
    let mut message = db.get_message_exact("m1").unwrap().unwrap();
    message.id = "f1".into();
    message.external_id = "ext-m9".into(); // after `ext-m1`: Slack ids are in order
    message.body = Some("hey <@U1>".into());
    message.timestamp += 100;
    message.is_read = None;
    db.upsert_message(&message).unwrap();
    let w = Watch::start(&sb, &["--since", &start, "--full", "--type", "message.new"]);
    let line = w.change();
    assert_eq!(line["message"]["is_read"], false);
    assert_eq!(line["message"]["mentions"][0]["id"], "U1");
}

#[test]
fn filters_and_full_objects() {
    let sb = SeededStore::new();
    let db = sb.db();
    let start = db.last_change().unwrap().to_string();
    store_message(&db, "f1");
    db.mark_message_edited("f1", "edited", 5).unwrap();
    db.update_conversation_mute("c-chan", true).unwrap();
    db.set_sync_state("feed", "supervisor_status", "running since X")
        .unwrap();
    sb.append_config("[[connections]]\nid = \"feed\"\ntype = \"hackernews\"\n");
    let watch = |args: &[&str]| Watch::start(&sb, &[&["--since", start.as_str()], args].concat());

    let w = watch(&["--full"]);
    let lines: Vec<Value> = (0..4).map(|_| w.change()).collect();
    assert_eq!(lines[0]["message"]["body"], "edited", "as it is now");
    assert_eq!(lines[1]["type"], "message.edited");
    assert_eq!(
        lines[1]["message"]["conversation_name"],
        "Direct With Alice"
    );
    assert_eq!(lines[2]["conversation"]["is_muted"], true);
    assert_eq!(lines[3]["status"], "running since X");
    assert_eq!(lines[3]["connector"], "hackernews", "from the config");
    assert!(lines[3].get("message_id").is_none());

    let types = |args: &[&str]| {
        let w = watch(args);
        assert_eq!(w.next()["type"], "ping");
        let first = w.change();
        (first, w)
    };
    for args in [
        &[
            "--type",
            "message.edited,sync.status",
            "--connector",
            "slack",
        ][..],
        &["--type", "message.edited", "--conversation", "c-dm"],
        &["--type", "message.edited", "--connection", "SLACK"],
    ] {
        let (line, w) = types(args);
        assert_eq!(line["type"], "message.edited", "{args:?}");
        assert!(w.quiet(), "{args:?}");
    }
    let (line, w) = types(&["--conversation", "c-chan"]);
    assert_eq!(line["type"], "conversation.updated");
    assert!(w.quiet());
    let (line, w) = types(&["--connection", "feed"]);
    assert_eq!(line["type"], "sync.status");
    assert!(w.quiet());

    for bad in [
        &["watch", "--type", "message.read-by-aliens"][..],
        &["watch", "--conversation", "nope"],
    ] {
        let out = command(&sb, bad).output().unwrap();
        assert!(!out.status.success(), "{bad:?}");
        assert!(out.stdout.is_empty());
    }
}

/// A filter hides changes, but the pings say how far the watch got.
#[test]
fn pings_carry_the_position() {
    let sb = SeededStore::new();
    let db = sb.db();
    let watch = Watch::start(&sb, &["--ping", "1", "--type", "sync.status"]);
    let first = watch.next();
    store_message(&db, "hidden");
    let last = db.last_change().unwrap();
    assert!(first["seq"].as_i64().unwrap() < last);
    let deadline = Instant::now() + PATIENCE;
    loop {
        let line = watch.next();
        assert_eq!(line["type"], "ping");
        if line["seq"] == last {
            return;
        }
        assert!(Instant::now() < deadline);
    }
}

#[test]
fn a_closed_stdout_ends_it_quietly() {
    let sb = SeededStore::new();
    // Known without a write on Unix; elsewhere the next ping tells.
    let ping = if cfg!(unix) { "3600" } else { "1" };
    let mut child = command(&sb, &["watch", "--ping", ping])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    assert!(line.contains("ping"));
    drop(stdout);

    let deadline = Instant::now() + PATIENCE;
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("still running without a reader");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// It holds nothing between two reads: the WAL can be emptied under it.
#[test]
fn it_does_not_block_checkpoints() {
    let sb = SeededStore::new();
    let db = sb.db();
    let watch = Watch::start(&sb, &[]);
    watch.next();
    store_message(&db, "n1");
    watch.change();
    let wal = sb.dir().join("store").join("void.db-wal");
    assert!(wal.metadata().unwrap().len() > 0);
    let deadline = Instant::now() + PATIENCE;
    while wal.metadata().unwrap().len() > 0 {
        assert!(Instant::now() < deadline, "never emptied");
        db.checkpoint().unwrap();
    }
    store_message(&db, "n2");
    assert_eq!(watch.change()["message_id"], "n2");
}

/// `void sync clear`, or a backup put back.
#[cfg(unix)]
#[test]
fn a_replaced_database_is_a_reset() {
    let sb = SeededStore::new();
    let watch = Watch::start(&sb, &[]);
    watch.next();
    let store = sb.dir().join("store");
    for file in ["void.db", "void.db-wal", "void.db-shm"] {
        let _ = std::fs::remove_file(store.join(file));
    }
    // The watch waits, and does not create a database of its own.
    std::thread::sleep(Duration::from_millis(700));
    assert!(!store.join("void.db").exists());

    let db = sb.db();
    assert_eq!(watch.change()["type"], "reset");
    db.set_sync_state("x", "supervisor_status", "starting")
        .unwrap();
    assert_eq!(watch.change()["type"], "sync.status");
}

#[test]
fn a_hook_agent_may_not_watch() {
    let sb = SeededStore::new();
    let hooks = sb.dir().join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    std::fs::write(
        hooks.join("h.toml"),
        "name = \"h\"\nenabled = true\n[trigger]\ntype = \"new_message\"\n\
         [prompt]\ntext = \"x\"\n",
    )
    .unwrap();
    let out = command(&sb, &["watch", "--full"])
        .env("VOID_HOOK", "h")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("never allowed"), "{stderr}");
}
