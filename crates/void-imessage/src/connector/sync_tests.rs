//! Tests for the sync loop, over a synthetic `chat.db` and an in-memory store.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use void_core::db::Database;

use super::super::store::APPLE_EPOCH_OFFSET;
use super::super::test_fixtures::{add_chat, add_handle, join_chat, make_chat_db};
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
                rusqlite::params![rowid, format!("g{rowid}"), text, self.handle, apple_ns(unix)],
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
    poll_once(db, CONN, path, backfill_days, &CancellationToken::new())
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

    let read = poll_once(&db, CONN, &f.path, 15, &cancel).await.unwrap();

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

/// A row that fails to store must not be skipped: the cursor stops before it
/// and the next pass stores it (IMSG-05).
#[tokio::test]
async fn failed_row_stops_the_cursor_and_is_retried() {
    let f = fixture();
    let now = chrono::Utc::now().timestamp();
    for rowid in 1..=4 {
        f.add_message(rowid, now - 60, "m");
    }
    let db = Database::open_in_memory().unwrap();
    save_cursor(&db, CONN, 0).unwrap();

    let failing = |db: &Database, id: &str, row: &store::ImessageRow| {
        if row.rowid == 3 {
            anyhow::bail!("database is locked");
        }
        ingest_row(db, id, row)
    };
    assert!(poll_batch_with(&db, CONN, &f.path, 15, now, failing).is_err());
    assert_eq!(load_cursor(&db, CONN).unwrap(), Some(2));
    assert!(stored(&db, 2));
    assert!(!stored(&db, 3));

    assert_eq!(poll_batch(&db, CONN, &f.path, 15, now).unwrap(), 2);
    assert!(stored(&db, 3));
    assert!(stored(&db, 4));
    assert_eq!(load_cursor(&db, CONN).unwrap(), Some(4));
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

    assert_eq!(poll_batch(&db, CONN, &f.path, 15, now).unwrap(), 0);
    assert_eq!(load_cursor(&db, CONN).unwrap(), Some(0));

    // Messages writes the join; the next pass files it under the chat.
    join_chat(&f.conn, f.chat, 1);
    assert_eq!(poll_batch(&db, CONN, &f.path, 15, now).unwrap(), 1);
    let msg = db
        .find_message_by_external_id(CONN, &format!("imessage_{CONN}_g1"))
        .unwrap()
        .unwrap();
    assert_eq!(msg.conversation_id, format!("im_{CONN}_iMessage;-;+15551234567"));
}
