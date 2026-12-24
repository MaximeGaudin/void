//! Tests for the sync loop, over a synthetic `chat.db` and an in-memory store.

use std::path::PathBuf;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use void_core::db::Database;
use void_core::test_fixtures::make_conversation;

use super::super::store::APPLE_EPOCH_OFFSET;
use super::super::test_fixtures::{add_attachment, add_chat, add_handle, join_chat, make_chat_db};
use super::*;

const CONN: &str = "im";

/// Apple nanosecond timestamp for a Unix time.
fn apple_ns(unix: i64) -> i64 {
    (unix - APPLE_EPOCH_OFFSET) * 1_000_000_000
}

struct Fixture {
    _dir: tempfile::TempDir,
    path: PathBuf,
    conn: rusqlite::Connection,
    chat: i64,
    handle: i64,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.db");
    let conn = make_chat_db(&path);
    let handle = add_handle(&conn, "+15551234567");
    let chat = add_chat(&conn, "iMessage;-;+15551234567", 45, "+15551234567", None);
    Fixture {
        _dir: dir,
        path,
        conn,
        chat,
        handle,
    }
}

impl Fixture {
    fn add_message(&self, rowid: i64, unix: i64, text: &str) {
        self.conn
            .execute(
                "INSERT INTO message (ROWID, guid, text, handle_id, service, date)
                 VALUES (?1, ?2, ?3, ?4, 'iMessage', ?5)",
                rusqlite::params![
                    rowid,
                    format!("g{rowid}"),
                    text,
                    self.handle,
                    apple_ns(unix)
                ],
            )
            .unwrap();
        join_chat(&self.conn, self.chat, rowid);
    }
}

fn stored(db: &Database, rowid: i64) -> bool {
    db.message_exists(CONN, &format!("imessage_{CONN}_g{rowid}"))
        .unwrap()
}

async fn poll(db: &Arc<Database>, path: &Path, backfill_days: u64) -> usize {
    poll_once(
        db,
        CONN,
        path,
        backfill_days,
        &Arc::default(),
        &CancellationToken::new(),
    )
    .await
    .unwrap()
}

/// The first sync must not import the whole history: only the backfill
/// window (IMSG-03).
#[tokio::test]
async fn first_sync_skips_rows_older_than_the_backfill_window() {
    let f = fixture();
    let now = chrono::Utc::now().timestamp();
    let two_years = 2 * 365 * 86_400;
    f.add_message(1, now - two_years, "ancient");
    f.add_message(2, now - two_years + 60, "ancient too");
    f.add_message(3, now - 3_600, "recent");
    let db = Arc::new(Database::open_in_memory().unwrap());

    poll(&db, &f.path, 15).await;

    assert!(!stored(&db, 1));
    assert!(!stored(&db, 2));
    assert!(stored(&db, 3));
}

/// An old row inserted late (iCloud download) must not hide recent rows
/// with lower ROWIDs.
#[tokio::test]
async fn first_sync_starts_at_the_first_recent_row_not_after_the_last_old_one() {
    let f = fixture();
    let now = chrono::Utc::now().timestamp();
    f.add_message(1, now - 400 * 86_400, "old");
    f.add_message(2, now - 60, "recent");
    f.add_message(3, now - 400 * 86_400, "old, downloaded later");
    let db = Arc::new(Database::open_in_memory().unwrap());

    poll(&db, &f.path, 15).await;

    assert!(!stored(&db, 1));
    assert!(stored(&db, 2));
}

#[tokio::test]
async fn first_sync_on_a_store_with_nothing_recent_starts_at_the_end() {
    let f = fixture();
    let now = chrono::Utc::now().timestamp();
    f.add_message(1, now - 400 * 86_400, "old");
    let db = Arc::new(Database::open_in_memory().unwrap());

    assert_eq!(poll(&db, &f.path, 15).await, 0);
    assert_eq!(load_cursor(&db, CONN).unwrap(), Some(1));

    // Later rows are picked up from there.
    f.add_message(2, now, "new");
    poll(&db, &f.path, 15).await;
    assert!(stored(&db, 2));
}

#[tokio::test]
async fn polling_twice_is_a_no_op() {
    let f = fixture();
    let now = chrono::Utc::now().timestamp();
    f.add_message(1, now, "one");
    let db = Arc::new(Database::open_in_memory().unwrap());

    assert_eq!(poll(&db, &f.path, 15).await, 1);
    assert_eq!(poll(&db, &f.path, 15).await, 0);
    assert!(stored(&db, 1));
}

/// A large catch-up is split in batches and checks cancellation between
/// them: a cancelled sync returns without reading anything.
#[tokio::test]
async fn cancelled_poll_returns_promptly_without_reading() {
    let f = fixture();
    let now = chrono::Utc::now().timestamp();
    for rowid in 1..=(BATCH_SIZE as i64 + 5) {
        f.add_message(rowid, now, "bulk");
    }
    let db = Arc::new(Database::open_in_memory().unwrap());
    let cancel = CancellationToken::new();
    cancel.cancel();

    let read = poll_once(&db, CONN, &f.path, 15, &Arc::default(), &cancel)
        .await
        .unwrap();

    assert_eq!(read, 0);
    assert!(!stored(&db, 1));
}

#[tokio::test]
async fn catch_up_crosses_the_batch_boundary() {
    let f = fixture();
    let now = chrono::Utc::now().timestamp();
    let last = BATCH_SIZE as i64 + 1;
    for rowid in 1..=last {
        f.add_message(rowid, now, "bulk");
    }
    let db = Arc::new(Database::open_in_memory().unwrap());

    assert_eq!(poll(&db, &f.path, 15).await, last as usize);
    assert!(stored(&db, last));
    assert_eq!(load_cursor(&db, CONN).unwrap(), Some(last));
}

/// A batch that fails to store must not be skipped: it is written in one
/// transaction, so nothing of it lands, the cursor stays before it and the
/// next pass stores it (IMSG-05, IMSG-03).
#[tokio::test]
async fn failed_batch_leaves_the_cursor_and_is_retried() {
    let f = fixture();
    let now = chrono::Utc::now().timestamp();
    for rowid in 1..=4 {
        f.add_message(rowid, now - 60, "m");
    }
    let db = Database::open_in_memory().unwrap();
    save_cursor(&db, CONN, 0).unwrap();

    let failing = |_: &Database, _: &[void_core::models::Message]| -> anyhow::Result<()> {
        anyhow::bail!("database is locked")
    };
    assert!(poll_batch_with(&db, CONN, &f.path, 15, &Contacts::default(), now, failing).is_err());
    assert_eq!(load_cursor(&db, CONN).unwrap(), Some(0));
    assert!(!stored(&db, 1));

    assert_eq!(
        poll_batch(&db, CONN, &f.path, 15, &Contacts::default(), now).unwrap(),
        4
    );
    assert!(stored(&db, 1) && stored(&db, 4));
    assert_eq!(load_cursor(&db, CONN).unwrap(), Some(4));
}

/// One write per batch: the messages of a pass reach the store in a single
/// `upsert_messages` call.
#[tokio::test]
async fn a_batch_is_written_in_one_call() {
    let f = fixture();
    let now = chrono::Utc::now().timestamp();
    for rowid in 1..=5 {
        f.add_message(rowid, now - 60, "m");
    }
    let db = Database::open_in_memory().unwrap();
    save_cursor(&db, CONN, 0).unwrap();
    let calls = std::sync::Mutex::new(Vec::new());
    let counting = |db: &Database, msgs: &[void_core::models::Message]| -> anyhow::Result<()> {
        calls.lock().unwrap().push(msgs.len());
        db.upsert_messages(msgs)?;
        Ok(())
    };
    assert_eq!(
        poll_batch_with(&db, CONN, &f.path, 15, &Contacts::default(), now, counting).unwrap(),
        5
    );
    assert_eq!(*calls.lock().unwrap(), vec![5]);
}

/// A fresh row whose chat join is not written yet waits for the next pass
/// instead of being filed under its handle.
#[tokio::test]
async fn fresh_row_without_chat_join_is_retried_not_misfiled() {
    let f = fixture();
    let now = chrono::Utc::now().timestamp();
    f.conn
        .execute(
            "INSERT INTO message (ROWID, guid, text, handle_id, service, date)
             VALUES (1, 'g1', 'just now', ?1, 'iMessage', ?2)",
            rusqlite::params![f.handle, apple_ns(now)],
        )
        .unwrap();
    let db = Database::open_in_memory().unwrap();
    save_cursor(&db, CONN, 0).unwrap();

    assert_eq!(
        poll_batch(&db, CONN, &f.path, 15, &Contacts::default(), now).unwrap(),
        0
    );
    assert_eq!(load_cursor(&db, CONN).unwrap(), Some(0));

    // Messages writes the join; the next pass files it under the chat.
    join_chat(&f.conn, f.chat, 1);
    assert_eq!(
        poll_batch(&db, CONN, &f.path, 15, &Contacts::default(), now).unwrap(),
        1
    );
    let msg = db
        .find_message_by_external_id(CONN, &format!("imessage_{CONN}_g1"))
        .unwrap()
        .unwrap();
    assert_eq!(
        msg.conversation_id,
        format!("im_{CONN}_iMessage;-;+15551234567")
    );
}

// -- tapbacks, attachments, edits (IMSG-06) --

fn insert_row(f: &Fixture, rowid: i64, sql_cols: &str, sql_vals: &str) {
    f.conn
        .execute(
            &format!(
                "INSERT INTO message (ROWID, guid, handle_id, service, date, {sql_cols})
                 VALUES (?1, ?2, ?3, 'iMessage', ?4, {sql_vals})"
            ),
            rusqlite::params![
                rowid,
                format!("g{rowid}"),
                f.handle,
                apple_ns(chrono::Utc::now().timestamp() - 60)
            ],
        )
        .unwrap();
    join_chat(&f.conn, f.chat, rowid);
}

fn message(db: &Database, rowid: i64) -> void_core::models::Message {
    db.find_message_by_external_id(CONN, &format!("imessage_{CONN}_g{rowid}"))
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn tapback_is_folded_into_its_target_not_stored_as_a_message() {
    let f = fixture();
    f.add_message(1, chrono::Utc::now().timestamp() - 120, "see you at 8");
    insert_row(
        &f,
        2,
        "text, associated_message_type, associated_message_guid",
        "'Loved “see you at 8”', 2000, 'p:0/g1'",
    );
    let db = Arc::new(Database::open_in_memory().unwrap());

    poll(&db, &f.path, 15).await;

    assert!(!stored(&db, 2), "a tapback is not a message");
    let target = message(&db, 1);
    let reactions = &target.metadata.unwrap()["reactions"];
    assert_eq!(reactions[0]["emoji"], "❤️");
    assert_eq!(reactions[0]["sender"], "+15551234567");
    assert_eq!(reactions[0]["is_from_me"], false);

    // Removing the tapback empties the list.
    insert_row(
        &f,
        3,
        "associated_message_type, associated_message_guid",
        "3000, 'p:0/g1'",
    );
    poll(&db, &f.path, 15).await;
    let target = message(&db, 1);
    assert_eq!(target.metadata.unwrap()["reactions"], serde_json::json!([]));
}

/// Changing a tapback adds the new one and removes the old one; the removal
/// can come last.
#[tokio::test]
async fn removing_a_tapback_leaves_one_of_another_kind() {
    let f = fixture();
    f.add_message(1, chrono::Utc::now().timestamp() - 120, "see you at 8");
    let columns = "associated_message_type, associated_message_guid, associated_message_emoji";
    let emojis = |db: &Database| -> Vec<String> {
        message(db, 1).metadata.unwrap()["reactions"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| r["emoji"].as_str().unwrap().to_string())
            .collect()
    };
    let db = Arc::new(Database::open_in_memory().unwrap());
    for (rowid, values, expected) in [
        (2, "2000, 'p:0/g1', NULL", vec!["❤️"]),
        (3, "2001, 'p:0/g1', NULL", vec!["👍"]),
        (4, "3000, 'p:0/g1', NULL", vec!["👍"]),
        (5, "2006, 'p:0/g1', '🎉'", vec!["🎉"]),
        (6, "3001, 'p:0/g1', NULL", vec!["🎉"]),
        (7, "3006, 'p:0/g1', '🔥'", vec!["🎉"]),
        (8, "3006, 'p:0/g1', '🎉'", vec![]),
    ] {
        insert_row(&f, rowid, columns, values);
        poll(&db, &f.path, 15).await;
        assert_eq!(emojis(&db), expected, "after row {rowid}");
    }
}

/// A reaction with any emoji (type 2006) names it in its own column, which
/// older macOS versions do not have.
#[tokio::test]
async fn a_custom_emoji_reaction_is_stored_with_its_emoji() {
    for (column, expected) in [(true, "🎉"), (false, "emoji")] {
        let f = fixture();
        f.add_message(1, chrono::Utc::now().timestamp() - 120, "we won");
        insert_row(
            &f,
            2,
            "associated_message_type, associated_message_guid, associated_message_emoji",
            "2006, 'p:0/g1', '🎉'",
        );
        if !column {
            f.conn
                .execute(
                    "ALTER TABLE message DROP COLUMN associated_message_emoji",
                    [],
                )
                .unwrap();
        }
        let db = Arc::new(Database::open_in_memory().unwrap());

        poll(&db, &f.path, 15).await;

        let reactions = &message(&db, 1).metadata.unwrap()["reactions"];
        assert_eq!(reactions[0]["emoji"], expected);
    }
}

#[tokio::test]
async fn attachment_row_gets_a_media_type_and_a_readable_body() {
    let f = fixture();
    insert_row(&f, 1, "text, cache_has_attachments", "'\u{FFFC}', 1");
    f.conn
        .execute(
            "INSERT INTO attachment (ROWID, guid, filename, mime_type, transfer_name, total_bytes)
             VALUES (1, 'a1', '~/Library/Messages/Attachments/IMG_1.HEIC', 'image/heic', 'IMG_1.HEIC', 1234)",
            [],
        )
        .unwrap();
    f.conn
        .execute(
            "INSERT INTO message_attachment_join (message_id, attachment_id) VALUES (1, 1)",
            [],
        )
        .unwrap();
    let db = Arc::new(Database::open_in_memory().unwrap());

    poll(&db, &f.path, 15).await;

    let msg = message(&db, 1);
    assert_eq!(msg.media_type.as_deref(), Some("image"));
    assert_eq!(msg.body.as_deref(), Some("📎 IMG_1.HEIC"));
    assert_eq!(
        msg.metadata.unwrap()["attachments"][0]["mime_type"],
        "image/heic"
    );
}

/// Stickers and link previews are not files the sender attached.
#[tokio::test]
async fn stickers_and_link_previews_are_not_attachments() {
    let f = fixture();
    let preview = "x.pluginPayloadAttachment";
    insert_row(&f, 1, "text", "'https://example.com'");
    add_attachment(&f.conn, 1, Some(preview), preview, false);
    insert_row(&f, 2, "text", "'\u{FFFC}'");
    add_attachment(&f.conn, 2, Some("s.png"), "s.png", true);
    insert_row(&f, 3, "text", "'\u{FFFC}'");
    add_attachment(&f.conn, 3, Some("s.png"), "s.png", true);
    add_attachment(&f.conn, 3, Some("doc.pdf"), "doc.pdf", false);
    let db = Arc::new(Database::open_in_memory().unwrap());

    poll(&db, &f.path, 15).await;

    let link = message(&db, 1);
    assert_eq!(link.media_type, None);
    assert_eq!(link.body.as_deref(), Some("https://example.com"));
    assert!(link.metadata.unwrap().get("attachments").is_none());
    let sticker = message(&db, 2);
    assert_eq!(sticker.media_type, None);
    assert_eq!(sticker.body.as_deref(), Some("🖼️ Sticker"));
    let doc = message(&db, 3).metadata.unwrap();
    assert_eq!(doc["attachments"].as_array().unwrap().len(), 1);
    assert_eq!(doc["attachments"][0]["guid"], "doc.pdf");
}

/// Messages stored before that rule are corrected once, and keep their state.
#[tokio::test]
async fn stored_link_previews_are_removed_once() {
    let f = fixture();
    let preview = "x.pluginPayloadAttachment";
    insert_row(&f, 1, "text", "'https://example.com'");
    add_attachment(&f.conn, 1, Some(preview), preview, false);
    let db = Arc::new(Database::open_in_memory().unwrap());
    poll(&db, &f.path, 15).await;
    // As an earlier version stored it.
    let mut old = message(&db, 1);
    old.media_type = Some("document".into());
    old.metadata = Some(serde_json::json!({
        "attachments": [{ "transfer_name": preview }],
        "reactions": [{ "emoji": "👍", "sender": "me" }],
    }));
    db.upsert_message(&old).unwrap();
    db.mark_message_archived_with_context(&old.id).unwrap();
    poll(&db, &f.path, 15).await;
    assert!(message(&db, 1).media_type.is_some(), "runs only once");

    db.set_sync_state(CONN, "imessage_decorations_dropped", "")
        .unwrap();
    poll(&db, &f.path, 15).await;
    let fixed = message(&db, 1);
    assert_eq!(fixed.media_type, None);
    assert!(fixed.is_archived);
    let metadata = fixed.metadata.unwrap();
    assert!(metadata.get("attachments").is_none());
    assert_eq!(metadata["reactions"][0]["emoji"], "👍");
}

#[tokio::test]
async fn inline_reply_records_its_target() {
    let f = fixture();
    insert_row(&f, 1, "text, thread_originator_guid", "'yes', 'g0'");
    let db = Arc::new(Database::open_in_memory().unwrap());
    poll(&db, &f.path, 15).await;
    assert_eq!(
        message(&db, 1).reply_to_id.as_deref(),
        Some(format!("imessage_{CONN}_g0").as_str())
    );
}

/// The ROWID cursor reads a row once; an edit or an unsend afterwards must
/// still reach the store.
#[tokio::test]
async fn edited_and_unsent_messages_are_refreshed() {
    let f = fixture();
    let now = chrono::Utc::now().timestamp();
    f.add_message(1, now - 120, "original");
    f.add_message(2, now - 110, "oops");
    let db = Arc::new(Database::open_in_memory().unwrap());
    poll(&db, &f.path, 15).await;
    // The first pass only sets the edit watermark, to the current time.
    let watermark = chrono::Utc::now().timestamp();

    f.conn
        .execute(
            "UPDATE message SET text = 'edited', date_edited = ?1 WHERE ROWID = 1",
            [apple_ns(watermark + 5)],
        )
        .unwrap();
    f.conn
        .execute(
            "UPDATE message SET date_retracted = ?1 WHERE ROWID = 2",
            [apple_ns(watermark + 6)],
        )
        .unwrap();
    poll(&db, &f.path, 15).await;

    assert_eq!(message(&db, 1).body.as_deref(), Some("edited"));
    assert_eq!(message(&db, 1).edited_at(), Some(watermark + 5));
    let unsent = message(&db, 2);
    assert_eq!(unsent.deleted_at(), Some(watermark + 6));
    assert_eq!(unsent.body, None);
    assert_eq!(unsent.metadata.unwrap()["retracted"], true);
}

/// An edit has a sub-second date: it is refreshed once, not on every pass.
#[tokio::test]
async fn an_edit_is_refreshed_once() {
    let f = fixture();
    let now = chrono::Utc::now().timestamp();
    f.add_message(1, now - 120, "original");
    let db = Arc::new(Database::open_in_memory().unwrap());
    poll(&db, &f.path, 15).await;
    // As void 1.6 and older wrote it.
    db.set_sync_state(CONN, "imessage_edit_watermark", &now.to_string())
        .unwrap();
    let edit = |text: &str, date: i64| {
        f.conn
            .execute(
                "UPDATE message SET text = ?1, date_edited = ?2 WHERE ROWID = 1",
                rusqlite::params![text, date],
            )
            .unwrap();
    };
    let refresh = || refresh_changed(&db, CONN, &f.path, &Contacts::default(), now).unwrap();

    edit("edited", apple_ns(now + 5) + 123_456_789);
    assert_eq!(refresh(), 1);
    assert_eq!(refresh(), 0, "nothing changed since");
    // A second edit within the same second is still seen.
    edit("edited again", apple_ns(now + 5) + 987_654_321);
    assert_eq!(refresh(), 1);
    assert_eq!(message(&db, 1).body.as_deref(), Some("edited again"));
}

/// Stores from older macOS versions lack the newer columns: sync still works.
#[tokio::test]
async fn store_without_the_newer_columns_still_syncs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.db");
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TABLE message (ROWID INTEGER PRIMARY KEY, guid TEXT, text TEXT, attributedBody BLOB,
            handle_id INTEGER, service TEXT, is_from_me INTEGER, date INTEGER);
         CREATE TABLE handle (ROWID INTEGER PRIMARY KEY, id TEXT);
         CREATE TABLE chat (ROWID INTEGER PRIMARY KEY, guid TEXT, style INTEGER, display_name TEXT);
         CREATE TABLE chat_message_join (chat_id INTEGER, message_id INTEGER);
         CREATE TABLE chat_handle_join (chat_id INTEGER, handle_id INTEGER);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message VALUES (1, 'g1', 'old mac', NULL, 0, 'SMS', 1, ?1)",
        [apple_ns(chrono::Utc::now().timestamp())],
    )
    .unwrap();
    conn.execute("INSERT INTO chat VALUES (1, 'SMS;-;+1555', 45, NULL)", [])
        .unwrap();
    conn.execute("INSERT INTO chat_message_join VALUES (1, 1)", [])
        .unwrap();
    let db = Arc::new(Database::open_in_memory().unwrap());

    poll(&db, &path, 15).await;
    poll(&db, &path, 15).await;

    assert!(stored(&db, 1));
}

// -- real-time trigger (IMSG-07) --

#[test]
fn store_change_filter_matches_the_database_files_only() {
    let db = std::ffi::OsStr::new("chat.db");
    let p = |s: &str| vec![PathBuf::from(s)];
    assert!(is_store_change(&p("/x/Messages/chat.db"), db));
    assert!(is_store_change(&p("/x/Messages/chat.db-wal"), db));
    assert!(is_store_change(&p("/x/Messages/chat.db-shm"), db));
    assert!(!is_store_change(&p("/x/Messages/other.db-wal"), db));
    assert!(!is_store_change(&p("/x/Messages/Attachments"), db));
}

/// A read does not change the store signature (no self-triggered loop); a
/// write does.
#[test]
fn store_signature_changes_on_writes_not_reads() {
    let f = fixture();
    f.conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    // The first open may create the WAL; Messages keeps one open anyway.
    drop(store::open_read_only(&f.path).unwrap());
    let before = store_signature(&f.path);
    let read = store::open_read_only(&f.path).unwrap();
    store::fetch_since(&read, 0, 10).unwrap();
    drop(read);
    assert_eq!(store_signature(&f.path), before);
    f.add_message(1, 0, "x");
    assert_ne!(store_signature(&f.path), before);
}

/// A row written to a WAL-mode store is synced long before the (one hour)
/// poll interval: the watcher triggers the pass.
#[tokio::test]
async fn new_row_is_synced_without_waiting_for_the_interval() {
    let f = fixture();
    f.conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    let db = Arc::new(Database::open_in_memory().unwrap());
    let cancel = CancellationToken::new();
    let task = {
        let (db, path, cancel) = (Arc::clone(&db), f.path.clone(), cancel.clone());
        tokio::spawn(async move { run_sync(&db, CONN, &path, 3600, 15, None, cancel).await })
    };
    // Let the initial pass run and the watcher start.
    tokio::time::sleep(Duration::from_millis(700)).await;

    f.add_message(1, chrono::Utc::now().timestamp() - 30, "live");

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !stored(&db, 1) && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    cancel.cancel();
    task.await.unwrap().unwrap();
    assert!(stored(&db, 1), "row not synced by the watcher");
}

// -- conversation names (IMSG-08) --

#[tokio::test]
async fn group_name_stays_stable_across_senders() {
    let f = fixture();
    let alice = add_handle(&f.conn, "+15550000001");
    let bob = add_handle(&f.conn, "+15550000002");
    let group = add_chat(&f.conn, "iMessage;+;chat7", 43, "chat7", None);
    for h in [alice, bob] {
        f.conn
            .execute(
                "INSERT INTO chat_handle_join (chat_id, handle_id) VALUES (?1, ?2)",
                [group, h],
            )
            .unwrap();
    }
    let now = chrono::Utc::now().timestamp() - 60;
    for (rowid, handle, from_me) in [(1, alice, 0), (2, bob, 0), (3, 0, 1)] {
        f.conn
            .execute(
                "INSERT INTO message (ROWID, guid, text, handle_id, is_from_me, date)
                 VALUES (?1, ?2, 'x', ?3, ?4, ?5)",
                rusqlite::params![rowid, format!("g{rowid}"), handle, from_me, apple_ns(now)],
            )
            .unwrap();
        join_chat(&f.conn, group, rowid);
    }
    let db = Arc::new(Database::open_in_memory().unwrap());

    poll(&db, &f.path, 15).await;

    let conv = db
        .get_conversation(&format!("im_{CONN}_iMessage;+;chat7"))
        .unwrap()
        .unwrap();
    assert_eq!(conv.name.as_deref(), Some("+15550000001, +15550000002"));
    assert_eq!(conv.kind, void_core::models::ConversationKind::Group);
}

#[tokio::test]
async fn chat_display_name_wins_and_follows_renames() {
    let f = fixture();
    let group = add_chat(&f.conn, "iMessage;+;chat8", 43, "chat8", Some("Family"));
    let now = chrono::Utc::now().timestamp() - 60;
    f.conn
        .execute(
            "INSERT INTO message (ROWID, guid, text, handle_id, date) VALUES (1, 'g1', 'x', ?1, ?2)",
            rusqlite::params![f.handle, apple_ns(now)],
        )
        .unwrap();
    join_chat(&f.conn, group, 1);
    let db = Arc::new(Database::open_in_memory().unwrap());
    poll(&db, &f.path, 15).await;
    let id = format!("im_{CONN}_iMessage;+;chat8");
    assert_eq!(
        db.get_conversation(&id).unwrap().unwrap().name.as_deref(),
        Some("Family")
    );

    f.conn
        .execute(
            "UPDATE chat SET display_name = 'Famille' WHERE ROWID = ?1",
            [group],
        )
        .unwrap();
    f.conn
        .execute(
            "INSERT INTO message (ROWID, guid, text, handle_id, date) VALUES (2, 'g2', 'y', ?1, ?2)",
            rusqlite::params![f.handle, apple_ns(now)],
        )
        .unwrap();
    join_chat(&f.conn, group, 2);
    poll(&db, &f.path, 15).await;
    assert_eq!(
        db.get_conversation(&id).unwrap().unwrap().name.as_deref(),
        Some("Famille")
    );
}

// -- resilience (IMSG-10) --

/// `tokio::time::interval(0)` panics; a zero interval must not take the
/// connector down.
#[tokio::test]
async fn zero_poll_interval_does_not_panic() {
    let f = fixture();
    let db = Arc::new(Database::open_in_memory().unwrap());
    let cancel = CancellationToken::new();
    let task = {
        let (db, path, cancel) = (Arc::clone(&db), f.path.clone(), cancel.clone());
        tokio::spawn(async move { run_sync(&db, CONN, &path, 0, 15, None, cancel).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    cancel.cancel();
    task.await.expect("no panic").unwrap();
}

/// R5-7: a message with no chat yet waits for the next pass. It may be the
/// reply that an `--unless-reply` message has to see.
#[tokio::test]
async fn a_row_left_for_later_may_be_a_reply() {
    let f = fixture();
    f.add_message(1, chrono::Utc::now().timestamp(), "a reply");
    let unlink = "DELETE FROM chat_message_join";
    f.conn.execute(unlink, []).unwrap();
    let db = Arc::new(Database::open_in_memory().unwrap());
    for linked in [false, true] {
        if linked {
            join_chat(&f.conn, f.chat, 1);
        }
        db.set_sync_state(CONN, "caught_up_at", "not said").unwrap();
        let known = || db.get_sync_state(CONN, "caught_up_at").unwrap().unwrap();
        let cancel = CancellationToken::new();
        let first_pass = async {
            while known() == "not said" {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            cancel.cancel();
        };
        let sync = run_sync(&db, CONN, &f.path, 3600, 15, None, cancel.clone());
        let (result, ()) = tokio::join!(sync, first_pass);
        result.unwrap();
        assert_eq!((stored(&db, 1), !known().is_empty()), (linked, linked));
    }
}

/// A store that keeps failing ends the sync with an error, so the
/// supervisor reports it, instead of looping on errors forever. Time is
/// paused: the retry after the first failure waits the (clamped) interval.
#[tokio::test(start_paused = true)]
async fn repeated_poll_failures_end_the_sync_with_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.db");
    std::fs::write(&path, b"this is not a sqlite database, not even close....").unwrap();
    let db = Arc::new(Database::open_in_memory().unwrap());

    let result = tokio::time::timeout(
        Duration::from_secs(120),
        run_sync_with(&db, CONN, &path, 1, 15, None, CancellationToken::new(), 2),
    )
    .await
    .expect("sync must give up, not loop forever");

    let err = result.unwrap_err();
    assert!(format!("{err:#}").contains("2 times in a row"), "{err:#}");
}

// -- row storage details (IMSG-11) --

#[tokio::test]
async fn own_message_is_sent_by_me_in_its_chat() {
    let f = fixture();
    f.conn
        .execute(
            "INSERT INTO message (ROWID, guid, text, handle_id, is_from_me, date)
             VALUES (1, 'g1', 'mine', ?1, 1, ?2)",
            rusqlite::params![f.handle, apple_ns(chrono::Utc::now().timestamp() - 60)],
        )
        .unwrap();
    join_chat(&f.conn, f.chat, 1);
    let db = Arc::new(Database::open_in_memory().unwrap());
    poll(&db, &f.path, 15).await;
    let msg = message(&db, 1);
    assert_eq!(msg.sender, "me");
    assert_eq!(
        msg.conversation_id,
        format!("im_{CONN}_iMessage;-;+15551234567")
    );
}

/// A settled row with neither a chat nor a handle is bookkeeping: skipped,
/// and the cursor moves past it.
#[tokio::test]
async fn row_without_chat_or_handle_is_skipped() {
    let f = fixture();
    f.conn
        .execute(
            "INSERT INTO message (ROWID, guid, text, handle_id, date) VALUES (1, 'g1', 'x', 0, ?1)",
            [apple_ns(chrono::Utc::now().timestamp() - 600)],
        )
        .unwrap();
    let db = Arc::new(Database::open_in_memory().unwrap());
    poll(&db, &f.path, 15).await;
    assert!(!stored(&db, 1));
    assert_eq!(load_cursor(&db, CONN).unwrap(), Some(1));
}

// -- hooks: first-sync backfill is not an event (CORE-04 / IMSG-03) --

#[derive(Default)]
struct CountingExecutor(std::sync::atomic::AtomicUsize);

#[async_trait::async_trait]
impl void_core::hooks::HookExecutor for CountingExecutor {
    async fn execute(
        &self,
        _hook: &void_core::hooks::Hook,
        prompt: &str,
        _run_id: &str,
        _cancel: &CancellationToken,
    ) -> anyhow::Result<void_core::hooks::HookExecResult> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(void_core::hooks::HookExecResult {
            input_prompt: prompt.into(),
            raw_output: String::new(),
            result_summary: "ok".into(),
            status: void_core::hooks::RunStatus::Success,
            error: None,
        })
    }
}

async fn hook_runs_after_settling(exec: &CountingExecutor) -> usize {
    tokio::time::sleep(Duration::from_millis(300)).await;
    exec.0.load(std::sync::atomic::Ordering::SeqCst)
}

#[tokio::test]
async fn first_sync_backfill_fires_no_hook_but_later_messages_do() {
    let f = fixture();
    let now = chrono::Utc::now().timestamp();
    f.add_message(1, now - 600, "already there");
    f.add_message(2, now - 500, "already there too");
    let db = Arc::new(Database::open_in_memory().unwrap());
    let exec = Arc::new(CountingExecutor::default());
    let mut hook = void_core::hooks::Hook::new(
        "count",
        void_core::hooks::Trigger::new_message(None),
        "{message_id}",
    );
    hook.max_message_age_secs = 0;
    db.set_hook_runner(Arc::new(
        void_core::hooks::HookRunner::new(vec![hook])
            .with_executor(Arc::clone(&exec) as Arc<dyn void_core::hooks::HookExecutor>),
    ));

    poll(&db, &f.path, 15).await;
    assert!(stored(&db, 1) && stored(&db, 2));
    assert_eq!(hook_runs_after_settling(&exec).await, 0);

    f.add_message(3, now, "new");
    poll(&db, &f.path, 15).await;
    assert_eq!(hook_runs_after_settling(&exec).await, 1);
}

// -- names from Contacts --

fn contacts_dir(entries: &[(&str, &str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("Sources/ACCOUNT");
    std::fs::create_dir_all(&source).unwrap();
    let conn = rusqlite::Connection::open(source.join("AddressBook-v22.abcddb")).unwrap();
    conn.execute_batch(
        "CREATE TABLE ZABCDRECORD (Z_PK INTEGER PRIMARY KEY, ZFIRSTNAME VARCHAR,
             ZLASTNAME VARCHAR, ZNICKNAME VARCHAR, ZORGANIZATION VARCHAR,
             ZTHUMBNAILIMAGEDATA BLOB);
         CREATE TABLE ZABCDPHONENUMBER (Z_PK INTEGER PRIMARY KEY, ZOWNER INTEGER, ZFULLNUMBER VARCHAR);
         CREATE TABLE ZABCDEMAILADDRESS (Z_PK INTEGER PRIMARY KEY, ZOWNER INTEGER, ZADDRESS VARCHAR);",
    )
    .unwrap();
    for (first, last, phone) in entries {
        conn.execute(
            "INSERT INTO ZABCDRECORD (ZFIRSTNAME, ZLASTNAME, ZTHUMBNAILIMAGEDATA)
             VALUES (?1, ?2, X'01FFD8FF')",
            [first, last],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ZABCDPHONENUMBER (ZOWNER, ZFULLNUMBER) VALUES (last_insert_rowid(), ?1)",
            [phone],
        )
        .unwrap();
    }
    dir
}

async fn pass(db: &Arc<Database>, path: &Path, book: &mut ContactBook) {
    run_pass_with_names(db, CONN, path, 15, book, &CancellationToken::new())
        .await
        .unwrap();
}

/// New messages carry the contact's name; messages and conversations stored
/// before Contacts could be read are renamed.
#[tokio::test]
async fn contact_names_apply_to_new_and_stored_messages() {
    let f = fixture();
    let db = Arc::new(Database::open_in_memory().unwrap());
    let now = chrono::Utc::now().timestamp();
    f.add_message(1, now - 100, "before");
    f.add_message(2, now - 90, "mine");
    f.conn
        .execute("UPDATE message SET is_from_me = 1 WHERE ROWID = 2", [])
        .unwrap();
    pass(&db, &f.path, &mut ContactBook::new(None)).await;
    let conv_id = format!("im_{CONN}_iMessage;-;+15551234567");
    let message = |rowid: i64| {
        db.find_message_by_external_id(CONN, &format!("imessage_{CONN}_g{rowid}"))
            .unwrap()
            .unwrap()
    };
    assert_eq!(message(1).sender_name.as_deref(), Some("+15551234567"));

    let dir = contacts_dir(&[("Alice", "Martin", "(555) 123-4567")]);
    let mut book = ContactBook::new(Some(dir.path().to_path_buf()));
    f.add_message(3, now - 80, "after");
    pass(&db, &f.path, &mut book).await;

    for rowid in [1, 3] {
        let m = message(rowid);
        assert_eq!(m.sender_name.as_deref(), Some("Alice Martin"));
        // The handle stays the sender: replies are addressed to it.
        assert_eq!(m.sender, "+15551234567");
        let picture = db.get_avatar(m.sender_avatar_url.as_deref().unwrap());
        assert_eq!(picture.unwrap().unwrap(), [0xff, 0xd8, 0xff]);
    }
    assert_eq!(message(2).sender_name.as_deref(), Some("me"));
    assert_eq!(message(2).sender_avatar_url, None);
    let conv = db.get_conversation(&conv_id).unwrap().unwrap();
    assert_eq!(conv.name.as_deref(), Some("Alice Martin"));
    assert_eq!(conv.external_id, "iMessage;-;+15551234567");
    assert_eq!(
        conv.metadata.unwrap()["avatar_url"].as_str(),
        message(1).sender_avatar_url.as_deref()
    );
    assert!(!book.refresh(), "unchanged contacts are not read again");
}

/// An unnamed group is called after its participants; a named one keeps its
/// name.
#[test]
fn group_names_use_contacts() {
    let db = Database::open_in_memory().unwrap();
    let mut contacts = Contacts::default();
    contacts.add_phone("+33612345678", "Alice", None);
    let group = |id: &str, name: &str| Conversation {
        id: id.into(),
        connection_id: CONN.into(),
        connector: CONNECTOR_ID.into(),
        external_id: format!("iMessage;+;{id}"),
        name: Some(name.into()),
        kind: ConversationKind::Group,
        last_message_at: Some(1),
        unread_count: Some(2),
        is_muted: true,
        metadata: None,
    };
    db.upsert_conversation(&group("a", "+33612345678, +33700000000"))
        .unwrap();
    db.upsert_conversation(&group("b", "Famille")).unwrap();
    assert_eq!(apply_contact_names(&db, CONN, &contacts).unwrap(), 1);
    let a = db.get_conversation("a").unwrap().unwrap();
    assert_eq!(a.name.as_deref(), Some("Alice, +33700000000"));
    assert_eq!((a.unread_count, a.is_muted), (Some(2), true));
    let b = db.get_conversation("b").unwrap().unwrap();
    assert_eq!(b.name.as_deref(), Some("Famille"));
}

/// What is read, or marked as unread, in Messages is followed, even for rows
/// the cursor is past.
#[tokio::test]
async fn read_state_follows_messages() {
    let f = fixture();
    let db = Arc::new(Database::open_in_memory().unwrap());
    let now = chrono::Utc::now().timestamp();
    for rowid in 1..=4 {
        f.add_message(rowid, now - 100 + rowid, "x");
    }
    let set = |sql: &str| f.conn.execute(sql, []).unwrap();
    set("UPDATE message SET is_from_me = 1 WHERE ROWID = 4");
    set("UPDATE message SET is_read = 1 WHERE ROWID = 1");
    let conv_id = format!("im_{CONN}_iMessage;-;+15551234567");
    let state = |rowid: i64| {
        let count = db.get_conversation(&conv_id).unwrap().unwrap().unread_count;
        let id = format!("imessage_{CONN}_g{rowid}");
        let message = db.find_message_by_external_id(CONN, &id).unwrap().unwrap();
        (count, message.is_read)
    };
    poll(&db, &f.path, 15).await;
    assert_eq!(state(1), (Some(2), Some(true)));
    assert_eq!(state(2), (Some(2), Some(false)));
    assert_eq!(state(4), (Some(2), Some(true)), "mine");

    set("UPDATE message SET is_read = 1");
    poll(&db, &f.path, 15).await;
    assert_eq!(state(2), (Some(0), Some(true)));

    set("UPDATE message SET is_read = 0 WHERE ROWID = 3");
    poll(&db, &f.path, 15).await;
    assert_eq!(state(3), (Some(1), Some(false)));

    // Stored by a version that did not know.
    let known = db.find_message_by_external_id(CONN, &format!("imessage_{CONN}_g3"));
    let known = known.unwrap().unwrap();
    let mut old = make_conversation("old", CONN, "old");
    old.connector = CONNECTOR_ID.into();
    old.unread_count = None;
    db.upsert_conversation(&old).unwrap();
    f.add_message(5, now - 10, "y");
    save_cursor(&db, CONN, 5).unwrap();
    db.upsert_message(&Message {
        id: "old-5".into(),
        external_id: format!("imessage_{CONN}_g5"),
        conversation_id: "old".into(),
        is_read: None,
        ..known
    })
    .unwrap();
    db.retain_sync_state(CONN, |key| key != "imessage_read_state_learnt")
        .unwrap();
    poll(&db, &f.path, 15).await;
    assert_eq!(
        db.get_message("old-5").unwrap().unwrap().is_read,
        Some(false)
    );
    let old = db.get_conversation("old").unwrap().unwrap();
    assert_eq!(old.unread_count, Some(1));
}

/// GH-236: the people of a group, named by Contacts, and the user.
#[test]
fn members_of_a_group_come_from_the_store() {
    let f = fixture();
    let group = add_chat(&f.conn, "iMessage;+;chat1", 43, "chat1", None);
    let bob = add_handle(&f.conn, "bob@example.com");
    for handle in [f.handle, bob, bob] {
        f.conn
            .execute(
                "INSERT INTO chat_handle_join (chat_id, handle_id) VALUES (?1, ?2)",
                [group, handle],
            )
            .unwrap();
    }
    let mut contacts = Contacts::default();
    contacts.add_phone("+15551234567", "Alice", None);
    let found = members(&f.path, "iMessage;+;chat1", &contacts).unwrap();
    let seen: Vec<_> = found
        .iter()
        .map(|m| (m.id.as_str(), m.name.as_deref(), m.is_me))
        .collect();
    assert_eq!(
        seen,
        [
            ("+15551234567", Some("Alice"), Some(false)),
            ("bob@example.com", None, Some(false)),
            (OWN_SENDER, None, Some(true)),
        ]
    );
    assert!(members(&f.path, "iMessage;+;other", &contacts).is_err());
}

impl Fixture {
    fn add_own_message(&self, rowid: i64, unix: i64) {
        self.add_message(rowid, unix, "mine");
        self.set(rowid, "is_from_me = 1, is_sent = 1");
    }

    fn set(&self, rowid: i64, values: &str) {
        self.conn
            .execute(
                &format!("UPDATE message SET {values} WHERE ROWID = ?1"),
                [rowid],
            )
            .unwrap();
    }
}

fn delivery(db: &Database, rowid: i64) -> Option<(DeliveryStatus, Option<i64>)> {
    message(db, rowid).delivery().map(|d| (d.status, d.at))
}

/// #240: the status changes after the message was stored, in any order.
#[tokio::test]
async fn the_status_of_a_stored_message_is_followed() {
    use DeliveryStatus::*;
    let f = fixture();
    let now = chrono::Utc::now().timestamp();
    for rowid in 1..=3 {
        f.add_own_message(rowid, now);
    }
    f.set(3, "is_sent = 0");
    f.add_message(4, now, "theirs");
    f.set(
        4,
        &format!("is_delivered = 1, date_read = {}", apple_ns(now)),
    );
    let db = Arc::new(Database::open_in_memory().unwrap());
    poll(&db, &f.path, 15).await;
    assert_eq!(delivery(&db, 1), Some((Sent, Some(now))));
    assert_eq!(delivery(&db, 3), None);
    assert_eq!(delivery(&db, 4), None);

    f.set(
        1,
        &format!("is_delivered = 1, date_read = {}", apple_ns(now + 9)),
    );
    f.set(2, "error = 22, is_sent = 0");
    f.set(3, "is_sent = 1");
    poll(&db, &f.path, 15).await;
    assert_eq!(delivery(&db, 1), Some((Read, Some(now + 9))));
    assert_eq!(delivery(&db, 2), Some((Failed, None)));
    assert_eq!(delivery(&db, 3), Some((Sent, Some(now))));

    // Sent again as a text message; and a receipt older than the last one.
    f.set(2, "error = 0, is_sent = 1");
    f.set(
        3,
        &format!("is_delivered = 1, date_delivered = {}", apple_ns(now + 1)),
    );
    poll(&db, &f.path, 15).await;
    assert_eq!(delivery(&db, 2), Some((Sent, Some(now))));
    assert_eq!(delivery(&db, 3), Some((Delivered, Some(now + 1))));
    assert_eq!(refresh_deliveries(&db, CONN, &f.path).unwrap(), 0);
}
