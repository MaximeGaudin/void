//! `void download` of an iMessage attachment, end to end over a synthetic
//! Messages folder. macOS only, like the connector.
#![cfg(target_os = "macos")]

use std::path::PathBuf;

use assert_cmd::Command;
use void_core::db::Database;
use void_core::models::ConversationKind;
use void_core::test_fixtures::{make_conversation_named, make_message};

const CONTENT: &[u8] = &[0xff, 0xd8, 0xff, 0x00, 0x0a];

struct Env {
    dir: tempfile::TempDir,
    config: PathBuf,
}

/// A store holding one message, `m1`, with the attachments `a.jpg` (on this
/// Mac) and `b.jpg` (in iCloud only).
fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let messages = dir.path().join("Messages");
    std::fs::create_dir_all(messages.join("Attachments")).unwrap();
    let file = messages.join("Attachments/a.jpg");
    std::fs::write(&file, CONTENT).unwrap();
    let chat_db = messages.join("chat.db");
    let conn = rusqlite::Connection::open(&chat_db).unwrap();
    conn.execute_batch(
        "CREATE TABLE message (ROWID INTEGER PRIMARY KEY, guid TEXT);
         CREATE TABLE attachment (ROWID INTEGER PRIMARY KEY, guid TEXT, filename TEXT,
             mime_type TEXT, transfer_name TEXT, total_bytes INTEGER, is_sticker INTEGER);
         CREATE TABLE message_attachment_join (message_id INTEGER, attachment_id INTEGER);
         INSERT INTO message VALUES (1, 'g1');
         INSERT INTO message_attachment_join VALUES (1, 1), (1, 2);
         INSERT INTO attachment VALUES (2, 'b', NULL, 'image/jpeg', 'b.jpg', 9, 0);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO attachment VALUES (1, 'a', ?1, 'image/jpeg', 'a.jpg', 5, 0)",
        [file.to_str()],
    )
    .unwrap();

    let store = dir.path().join("store");
    std::fs::create_dir_all(&store).unwrap();
    let db = Database::open(&store.join("void.db")).unwrap();
    let mut conv = make_conversation_named("c1", "im", "x", ConversationKind::Dm);
    conv.connector = "imessage".into();
    db.upsert_conversation(&conv).unwrap();
    let mut msg = make_message("m1", "c1", "im", "photos", 1_700_000_000);
    msg.connector = "imessage".into();
    msg.external_id = "imessage_im_g1".into();
    msg.metadata = Some(serde_json::json!({ "attachments": [
        { "guid": "a", "transfer_name": "a.jpg" },
        { "guid": "b", "transfer_name": "b.jpg" },
    ]}));
    db.upsert_message(&msg).unwrap();

    let config = dir.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[store]\npath = {store:?}\n\n[[connections]]\nid = \"im\"\n\
             type = \"imessage\"\ndb_path = {chat_db:?}\n"
        ),
    )
    .unwrap();
    Env { dir, config }
}

fn download(env: &Env, args: &[&str]) -> std::process::Output {
    Command::cargo_bin("void")
        .unwrap()
        .env_remove("VOID_HOOK")
        .env_remove("VOID_MCP")
        .arg("--config")
        .arg(&env.config)
        .args(["download", "m1"])
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn streams_or_saves_the_file_at_an_index() {
    let env = env();
    let out = download(&env, &["--index", "0", "--out", "-"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, CONTENT);

    let file = env.dir.path().join("out/a.jpg");
    let path = file.to_str().unwrap();
    let out = download(&env, &["--index", "0", "--convert", "jpeg", "--out", path]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(std::fs::read(&file).unwrap(), CONTENT);

    // The other one is only in iCloud: an error and no file.
    let missing = env.dir.path().join("b.jpg");
    let out = download(&env, &["--index", "1", "--out", missing.to_str().unwrap()]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("not on this Mac"), "{stderr}");
    assert!(!missing.exists());
}

#[test]
fn several_files_go_to_a_directory() {
    let env = env();
    let dir = env.dir.path().join("all");
    let out = download(&env, &["--out", dir.to_str().unwrap()]);
    // The one in iCloud only fails the command; the other is still saved.
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let envelope: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(envelope["error"], "1 of 2 item(s) failed");
    assert_eq!(envelope["data"][1]["index"], 1);
    assert_eq!(std::fs::read(dir.join("0_a.jpg")).unwrap(), CONTENT);
    assert!(!dir.join("1_b.jpg").exists());
}

/// A hook's agent may not create directories outside its download folders.
#[test]
fn an_agent_cannot_make_a_directory_anywhere() {
    let env = env();
    let hook = void_core::hooks::Hook::new("h", void_core::hooks::Trigger::new_message(None), "p");
    let hooks = void_core::hooks::hooks_dir_for(&env.config);
    void_core::hooks::create_hook(&hooks, &hook, true).unwrap();
    // Next to config.toml: refused although it is under the temporary folder.
    let target = env.dir.path().join("planted");
    let out = Command::cargo_bin("void")
        .unwrap()
        .env("VOID_HOOK", "h")
        .env_remove("VOID_MCP")
        .arg("--config")
        .arg(&env.config)
        .args(["download", "m1", "--out"])
        .arg(&target)
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(!target.exists());
}
