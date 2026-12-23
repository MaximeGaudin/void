//! Read paths that production code depends on and that had no test.

use super::fixtures::*;
use super::*;

#[test]
fn last_message_in_conversation_returns_the_newest() {
    let db = test_db();
    db.upsert_conversation(&make_conversation("c", "test-slack", "C"))
        .unwrap();
    db.upsert_conversation(&make_conversation("empty", "test-slack", "E"))
        .unwrap();
    for (id, ts) in [("a", 30), ("b", 10), ("c-new", 50), ("d", 20)] {
        db.upsert_message(&make_message(id, "c", "test-slack", id, ts))
            .unwrap();
    }
    let last = db.last_message_in_conversation("c").unwrap().unwrap();
    assert_eq!(last.id, "c-new");
    assert!(db.last_message_in_conversation("empty").unwrap().is_none());
}

#[test]
fn latest_message_timestamp_is_per_connection_and_connector() {
    let db = two_connections();
    db.upsert_message(&make_message("tg-200", "tg-C1", "tg", "newer", 9_000))
        .unwrap();
    assert_eq!(
        db.latest_message_timestamp("tg", "slack").unwrap(),
        Some(9_000)
    );
    assert_eq!(
        db.latest_message_timestamp("perso-tg", "slack").unwrap(),
        Some(1_000)
    );
    assert_eq!(db.latest_message_timestamp("tg", "gmail").unwrap(), None);
    assert_eq!(db.latest_message_timestamp("nope", "slack").unwrap(), None);
}

#[test]
fn messages_pending_file_download_selects_only_undownloaded_files() {
    let db = test_db();
    db.upsert_conversation(&make_conversation("c", "test-slack", "C"))
        .unwrap();
    let with_meta = |id: &str, ts: i64, meta: serde_json::Value| {
        let mut m = make_message(id, "c", "test-slack", id, ts);
        m.metadata = Some(meta);
        m
    };
    let url = "https://files.slack.com/x";
    for m in [
        with_meta(
            "pending",
            3,
            serde_json::json!({"files": [{"url_private": url}]}),
        ),
        with_meta(
            "done",
            2,
            serde_json::json!({"files": [{"url_private": url, "local_path": "/tmp/x"}]}),
        ),
        with_meta(
            "skipped",
            1,
            serde_json::json!({"files": [{"url_private": url, "download_skipped": "too_large"}]}),
        ),
        make_message("plain", "c", "test-slack", "no files", 4),
    ] {
        db.upsert_message(&m).unwrap();
    }

    let rows = db
        .messages_pending_file_download("test-slack", "slack", 10)
        .unwrap();
    assert_eq!(
        rows.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["pending"]
    );
    assert!(db
        .messages_pending_file_download("other", "slack", 10)
        .unwrap()
        .is_empty());
}

#[test]
fn open_readonly_refuses_an_older_schema() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("void.db");
    drop(Database::open(&path).unwrap());
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute("DELETE FROM schema_version WHERE version > 14", [])
        .unwrap();
    drop(conn);
    let err = Database::open_readonly(&path).err().unwrap().to_string();
    assert!(
        err.contains("v14") && err.contains("void remote update"),
        "{err}"
    );
}

#[test]
fn open_readonly_reads_but_does_not_write() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("void.db");
    {
        let db = Database::open(&path).unwrap();
        db.upsert_conversation(&make_conversation("c", "test-slack", "C"))
            .unwrap();
        db.upsert_message(&make_message("m", "c", "test-slack", "hello", 1))
            .unwrap();
    }
    let ro = Database::open_readonly(&path).unwrap();
    assert_eq!(
        ro.get_message("m").unwrap().unwrap().body.as_deref(),
        Some("hello")
    );
    assert_eq!(
        ro.search_messages("hello", None, None, 10, true)
            .unwrap()
            .len(),
        1
    );
    assert!(ro.set_sync_state("c", "k", "v").is_err());
}

#[test]
fn vacuum_after_prune_keeps_rows_and_fts_consistent() {
    let db = test_db();
    db.upsert_conversation(&make_conversation("c", "test-slack", "C"))
        .unwrap();
    for i in 0..20 {
        db.upsert_message(&make_message(
            &format!("m{i}"),
            "c",
            "test-slack",
            &format!("word{i} common"),
            i,
        ))
        .unwrap();
    }
    db.prune_messages_before(10).unwrap();
    db.vacuum().unwrap();

    assert_eq!(
        db.search_messages("common", None, None, 50, true)
            .unwrap()
            .len(),
        10
    );
    assert_eq!(
        db.search_messages("word15", None, None, 50, true)
            .unwrap()
            .len(),
        1
    );
    db.conn()
        .unwrap()
        .execute_batch("INSERT INTO messages_fts(messages_fts) VALUES('integrity-check')")
        .unwrap();
}

#[test]
fn two_handles_on_one_file_see_each_others_writes() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("void.db");
    // The sync daemon and a CLI command each open their own handle.
    let daemon = Database::open(&path).unwrap();
    let cli = Database::open(&path).unwrap();

    daemon
        .upsert_conversation(&make_conversation("c", "test-slack", "C"))
        .unwrap();
    let mut m = make_message("m", "c", "test-slack", "hi", 1);
    m.context_id = Some("T".into());
    assert!(daemon.upsert_message(&m).unwrap());
    assert!(
        !cli.upsert_message(&m).unwrap(),
        "already stored by the other handle"
    );

    let archived = cli.mark_message_archived_with_context("m").unwrap();
    assert_eq!(archived.len(), 1);
    assert!(daemon.get_message("m").unwrap().unwrap().is_archived);

    cli.snooze_message(&m, 1, 100).unwrap();
    assert_eq!(daemon.list_active_snoozes().unwrap().len(), 1);
}
