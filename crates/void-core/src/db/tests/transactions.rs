//! Write batching and transaction boundaries.

use super::fixtures::*;
use super::*;

#[test]
fn bulk_archive_before_returns_exactly_what_it_archives_under_concurrency() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("void.db");
    let cli = Database::open(&path).unwrap();
    cli.upsert_conversation(&make_conversation("c", "test-slack", "C"))
        .unwrap();
    let mut old = make_message("old", "c", "test-slack", "old", 10);
    old.synced_at = Some(10);
    cli.upsert_message(&old).unwrap();

    // The daemon holds the write lock and is about to commit another old row.
    let daemon = rusqlite::Connection::open(&path).unwrap();
    search_text::register_functions(&daemon).unwrap();
    daemon.execute_batch("BEGIN IMMEDIATE").unwrap();
    daemon
        .execute_batch(
            "INSERT INTO messages (id, conversation_id, connection_id, connector, external_id,
                                   sender, body, timestamp, synced_at)
             VALUES ('late', 'c', 'test-slack', 'slack', 'ext-late', 's', 'late', 20, 20)",
        )
        .unwrap();

    let worker = std::thread::spawn(move || cli.bulk_archive_before(100, None).unwrap());
    std::thread::sleep(std::time::Duration::from_millis(200));
    daemon.execute_batch("COMMIT").unwrap();
    let returned = worker.join().unwrap();

    let archived: i64 = daemon
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE is_archived = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let mut ids: Vec<&str> = returned.iter().map(|m| m.id.as_str()).collect();
    ids.sort();
    assert_eq!(
        archived as usize,
        returned.len(),
        "every archived row is returned"
    );
    assert_eq!(ids, ["late", "old"]);
}

#[test]
fn upsert_messages_batches_and_reports_newness() {
    let db = test_db();
    db.upsert_conversation(&make_conversation("c", "test-slack", "C"))
        .unwrap();
    let a = make_message("a", "c", "test-slack", "a", 1);
    let b = make_message("b", "c", "test-slack", "b", 2);
    assert_eq!(
        db.upsert_messages(std::slice::from_ref(&a)).unwrap(),
        [true]
    );
    assert_eq!(db.upsert_messages(&[a, b]).unwrap(), [false, true]);
    assert_eq!(
        db.recent_messages(None, None, 10, true, true)
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn upsert_messages_rolls_back_the_whole_batch_on_error() {
    let db = test_db();
    db.upsert_conversation(&make_conversation("c", "test-slack", "C"))
        .unwrap();
    let ok = make_message("ok", "c", "test-slack", "ok", 1);
    let orphan = make_message("orphan", "missing-conv", "test-slack", "x", 2);
    assert!(db.upsert_messages(&[ok, orphan]).is_err());
    assert!(db.get_message("ok").unwrap().is_none());
}

#[test]
fn archive_does_not_rewrite_the_search_index() {
    let db = test_db();
    let trigger: String = db
        .conn()
        .unwrap()
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name = 'search_message_update'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!trigger.contains("is_archived"), "{trigger}");

    db.upsert_conversation(&make_conversation("c", "test-slack", "C"))
        .unwrap();
    let mut m = make_message("m", "c", "test-slack", "findme", 1);
    db.upsert_message(&m).unwrap();
    db.mark_message_archived_with_context("m").unwrap();
    m.body = Some("edited".into());
    db.upsert_message(&m).unwrap();
    assert!(db
        .search_messages("findme", None, None, 5, true)
        .unwrap()
        .is_empty());
    assert_eq!(
        db.search_messages("edited", None, None, 5, true)
            .unwrap()
            .len(),
        1
    );
    db.conn()
        .unwrap()
        .execute_batch("INSERT INTO search_index(search_index) VALUES('integrity-check')")
        .unwrap();
}

#[test]
fn file_database_uses_synchronous_normal() {
    let tmp = tempfile::tempdir().unwrap();
    let db = Database::open(&tmp.path().join("void.db")).unwrap();
    let sync: i64 = db
        .conn()
        .unwrap()
        .query_row("PRAGMA synchronous", [], |r| r.get(0))
        .unwrap();
    assert_eq!(sync, 1, "NORMAL");
}

#[test]
fn pending_download_retries_a_message_with_one_missing_file() {
    let db = test_db();
    db.upsert_conversation(&make_conversation("c", "test-slack", "C"))
        .unwrap();
    let mut m = make_message("two-files", "c", "test-slack", "x", 1);
    m.metadata = Some(serde_json::json!({"files": [
        {"url_private": "https://files.slack.com/a", "local_path": "/tmp/a"},
        {"url_private": "https://files.slack.com/b"}
    ]}));
    db.upsert_message(&m).unwrap();
    let mut bad = make_message("bad-json", "c", "test-slack", "x", 2);
    bad.metadata = Some(serde_json::Value::String("url_private {".into()));
    db.upsert_message(&bad).unwrap();

    let rows = db
        .messages_pending_file_download("test-slack", "slack", 10)
        .unwrap();
    assert_eq!(
        rows.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["two-files"]
    );
}
