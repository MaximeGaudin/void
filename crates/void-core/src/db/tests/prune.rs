use super::fixtures::*;
use crate::db::Database;

#[test]
fn prune_messages_before_drops_old_rows_and_keeps_saved() {
    let db = test_db();
    let old_conv = make_conversation("old", "test-slack", "OLD");
    db.upsert_conversation(&old_conv).unwrap();
    let live_conv = make_conversation("live", "test-slack", "LIVE");
    db.upsert_conversation(&live_conv).unwrap();
    let mut gmail_conv = make_conversation("gmail", "me@gmail.com", "G1");
    gmail_conv.connector = "gmail".into();
    db.upsert_conversation(&gmail_conv).unwrap();

    let mut old = make_message("old", "old", "test-slack", "stale", 1_000);
    old.metadata = Some(serde_json::json!({
        "files": [{ "local_path": "/tmp/void-old.jpg" }]
    }));
    db.upsert_message(&old).unwrap();

    let mut saved = make_message("saved", "old", "test-slack", "pin", 1_000);
    saved.is_saved = true;
    saved.metadata = Some(serde_json::json!({
        "files": [{ "local_path": "/tmp/void-saved.jpg" }]
    }));
    db.upsert_message(&saved).unwrap();

    db.upsert_message(&make_message(
        "boundary",
        "live",
        "test-slack",
        "edge",
        2_000,
    ))
    .unwrap();
    db.upsert_message(&make_message("fresh", "live", "test-slack", "new", 3_000))
        .unwrap();

    let mut gmail_old = make_message("gmail-old", "gmail", "me@gmail.com", "newsletter", 500);
    gmail_old.connector = "gmail".into();
    db.upsert_message(&gmail_old).unwrap();
    let mut read_conv = make_conversation("gmail-read", "me@gmail.com", "G2");
    read_conv.connector = "gmail".into();
    db.upsert_conversation(&read_conv).unwrap();
    let mut gmail_archived =
        make_message("gmail-archived", "gmail-read", "me@gmail.com", "read", 500);
    gmail_archived.connector = "gmail".into();
    gmail_archived.is_archived = true;
    db.upsert_message(&gmail_archived).unwrap();

    let pruned = db.prune_messages_before(2_000).unwrap();

    assert_eq!(pruned.messages_deleted, 2);
    assert_eq!(pruned.conversations_deleted, 1);
    assert_eq!(pruned.file_paths, vec!["/tmp/void-old.jpg".to_string()]);

    assert!(db.get_message_exact("old").unwrap().is_none());
    assert!(db.get_message("gmail-archived").unwrap().is_none());
    // Still in the Gmail inbox.
    assert!(db.get_message("gmail-old").unwrap().is_some());
    assert!(db.get_conversation("gmail").unwrap().is_some());
    assert!(db.get_conversation("gmail-read").unwrap().is_none());

    assert!(
        db.get_message("saved").unwrap().is_some(),
        "saved rows stay"
    );
    assert!(db.get_conversation("old").unwrap().is_some());
    assert!(db.get_message("boundary").unwrap().is_some());
    assert!(db.get_message("fresh").unwrap().is_some());
    assert!(db.get_conversation("live").unwrap().is_some());
}

#[test]
fn prune_keeps_conversations_that_never_had_messages() {
    let db = test_db();
    // Slack stores every channel before fetching its history.
    db.upsert_conversation(&make_conversation("empty", "test-slack", "EMPTY"))
        .unwrap();
    db.upsert_conversation(&make_conversation("emptied", "test-slack", "GONE"))
        .unwrap();
    db.upsert_message(&make_message("m", "emptied", "test-slack", "old", 10))
        .unwrap();

    let pruned = db.prune_messages_before(100).unwrap();

    assert_eq!(pruned.messages_deleted, 1);
    assert_eq!(pruned.conversations_deleted, 1);
    assert!(db.get_conversation("emptied").unwrap().is_none());
    assert!(db.get_conversation("empty").unwrap().is_some());
}

#[test]
fn prune_conversation_delete_uses_the_conversation_index() {
    let db = test_db();
    let conn = db.conn().unwrap();
    conn.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS pruned_conversations (id TEXT PRIMARY KEY)",
    )
    .unwrap();
    let mut stmt = conn
        .prepare(&format!(
            "EXPLAIN QUERY PLAN {}",
            crate::db::messages::CONVERSATION_DELETE_SQL
        ))
        .unwrap();
    let plan: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let plan = plan.join("\n");
    assert!(!plan.contains("SCAN messages"), "{plan}");
    assert!(plan.contains("idx_messages_conv_ts"), "{plan}");
}

#[test]
fn last_message_lookup_uses_the_conversation_index() {
    let db = test_db();
    let conn = db.conn().unwrap();
    let plan: String = conn
        .prepare(
            "EXPLAIN QUERY PLAN SELECT id FROM messages WHERE conversation_id = ?1
             ORDER BY timestamp DESC LIMIT 1",
        )
        .unwrap()
        .query_map(["c"], |r| r.get::<_, String>(3))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .join("\n");
    assert!(plan.contains("idx_messages_conv_ts"), "{plan}");
}

#[test]
fn prune_deletes_orphaned_snoozes() {
    let db = test_db();
    db.upsert_conversation(&make_conversation("c", "test-slack", "C"))
        .unwrap();
    let old = make_message("old", "c", "test-slack", "old", 10);
    let fresh = make_message("fresh", "c", "test-slack", "fresh", 500);
    let mut ctx_old = make_message("ctx-old", "c", "test-slack", "t", 20);
    ctx_old.context_id = Some("T-old".into());
    let mut ctx_live_a = make_message("ctx-a", "c", "test-slack", "t", 30);
    ctx_live_a.context_id = Some("T-live".into());
    let mut ctx_live_b = make_message("ctx-b", "c", "test-slack", "t", 600);
    ctx_live_b.context_id = Some("T-live".into());
    for m in [&old, &fresh, &ctx_old, &ctx_live_a, &ctx_live_b] {
        db.upsert_message(m).unwrap();
    }
    db.snooze_message(&old, 1, 9_999).unwrap(); // message gone -> dropped
    db.snooze_message(&fresh, 1, 9_999).unwrap(); // kept
    db.snooze_message(&ctx_old, 1, 9_999).unwrap(); // whole group gone -> dropped
    db.snooze_message(&ctx_live_a, 1, 9_999).unwrap(); // group still has ctx-b -> kept
    db.conn()
        .unwrap()
        .execute("DELETE FROM messages WHERE id IN ('old', 'ctx-old')", [])
        .unwrap();

    let pruned = db.prune_messages_before(100).unwrap();

    assert_eq!(pruned.snoozes_deleted, 2);
    let mut keys: Vec<String> = db
        .list_active_snoozes()
        .unwrap()
        .into_iter()
        .map(|s| s.group_key)
        .collect();
    keys.sort();
    assert_eq!(keys, vec!["ctx:T-live", "msg:fresh"]);
}

#[test]
fn prune_drops_snoozes_resurfaced_before_the_cutoff() {
    let db = test_db();
    db.upsert_conversation(&make_conversation("c", "test-slack", "C"))
        .unwrap();
    let m = make_message("m", "c", "test-slack", "x", 500);
    db.upsert_message(&m).unwrap();
    let snooze = db.snooze_message(&m, 1, 20).unwrap();
    db.resurface_snooze(&snooze, 30).unwrap();

    let pruned = db.prune_messages_before(100).unwrap();
    assert_eq!(pruned.snoozes_deleted, 1);
    assert!(db.snooze_for_message(&m).unwrap().is_none());
}

#[test]
fn a_file_shared_twice_is_kept_while_a_newer_message_uses_it() {
    let db = test_db();
    db.upsert_conversation(&make_conversation("c", "test-slack", "C"))
        .unwrap();
    for (id, ts) in [("old", 1_000), ("new", 3_000)] {
        let mut m = make_message(id, "c", "test-slack", "file", ts);
        m.metadata = Some(serde_json::json!({ "files": [{ "local_path": "/f/a.png" }] }));
        db.upsert_message(&m).unwrap();
    }
    assert!(db
        .prune_messages_before(2_000)
        .unwrap()
        .file_paths
        .is_empty());
    let pruned = db.prune_messages_before(4_000).unwrap();
    assert_eq!(pruned.file_paths, ["/f/a.png"]);
}

/// VACUUM writes the whole database to the WAL, which used to keep that size.
#[test]
fn the_wal_is_emptied_after_a_vacuum() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("void.db");
    let db = Database::open(&path).unwrap();
    db.upsert_conversation(&make_conversation("c", "test-slack", "C"))
        .unwrap();
    for i in 0..200 {
        let body = "x".repeat(5_000);
        db.upsert_message(&make_message(&format!("m{i}"), "c", "test-slack", &body, i))
            .unwrap();
    }
    db.vacuum().unwrap();
    let wal = std::fs::metadata(dir.path().join("void.db-wal")).unwrap();
    assert_eq!(wal.len(), 0);
}

#[test]
fn removing_a_connection_removes_what_was_remembered_for_it() {
    let db = test_db();
    for id in ["wa", "wa/avatar", "wa/jid-alias", "wa2", "wa2/avatar"] {
        db.set_sync_state(id, "k", "v").unwrap();
    }
    db.clear_connection_data("wa").unwrap();
    let mut left: Vec<String> = db
        .list_sync_states()
        .unwrap()
        .into_iter()
        .map(|(id, _, _)| id)
        .collect();
    left.sort();
    assert_eq!(left, ["wa2", "wa2/avatar"]);
}

/// A conversation that waits for an answer outlives the retention period.
#[test]
fn prune_keeps_pending_conversations() {
    let db = test_db();
    for (id, metadata) in [
        ("pending", Some(serde_json::json!({"pending": true}))),
        ("answered", Some(serde_json::json!({"pending": false}))),
        ("plain", None),
    ] {
        let mut conv = make_conversation(id, "acc", id);
        conv.metadata = metadata;
        db.upsert_conversation(&conv).unwrap();
        let message = make_message(&format!("m-{id}"), id, "acc", "hello", 50);
        db.upsert_message(&message).unwrap();
    }
    db.prune_messages_before(100).unwrap();
    for (id, kept) in [("pending", true), ("answered", false), ("plain", false)] {
        assert_eq!(db.get_conversation(id).unwrap().is_some(), kept, "{id}");
        let message = db.get_message(&format!("m-{id}")).unwrap();
        assert_eq!(message.is_some(), kept, "{id}");
    }
}

/// Snoozing archives a mail, which ends the exemption of the Gmail inbox: it
/// was deleted before its wake-up.
#[test]
fn prune_keeps_snoozed_groups_until_a_while_after_they_are_back() {
    let db = test_db();
    let mut conv = make_conversation("c", "acc", "c");
    conv.connector = "gmail".into();
    db.upsert_conversation(&conv).unwrap();
    for (id, context) in [
        ("thread-1", Some("t")),
        ("thread-2", Some("t")),
        ("alone", None),
    ] {
        let mut msg = make_message(id, "c", "acc", "hello", 50);
        msg.connector = "gmail".into();
        msg.context_id = context.map(Into::into);
        db.upsert_message(&msg).unwrap();
        db.mark_message_archived(id).unwrap();
    }
    for id in ["thread-2", "alone"] {
        let msg = db.get_message(id).unwrap().unwrap();
        db.snooze_message(&msg, 60, 10_000).unwrap();
    }
    assert_eq!(db.prune_messages_before(100).unwrap().messages_deleted, 0);

    // Back in the inbox at 10 000, archived by Gmail since: a retention
    // period later they are like the others.
    for snooze in db.list_active_snoozes().unwrap() {
        db.resurface_snooze(&snooze, 10_000).unwrap();
    }
    for id in ["thread-1", "thread-2", "alone"] {
        db.mark_message_archived(id).unwrap();
    }
    assert_eq!(db.prune_messages_before(9_000).unwrap().messages_deleted, 0);
    let pruned = db.prune_messages_before(10_001).unwrap();
    assert_eq!((pruned.messages_deleted, pruned.snoozes_deleted), (3, 2));
}

/// The replies are read again when the message has to leave, which can be long
/// after the retention period.
#[test]
fn prune_keeps_the_replies_an_unless_reply_message_waits_for() {
    use crate::db::{Claim, ClaimFor, HeldBy, NewScheduled};
    let db = test_db();
    db.upsert_conversation(&make_conversation("c", "acc", "c"))
        .unwrap();
    for (id, at, mine) in [
        ("before", 99, Some(false)),
        ("reply", 100, Some(false)),
        ("mine", 101, Some(true)),
    ] {
        let mut msg = make_message(id, "c", "acc", "hello", at);
        msg.is_from_me = mine;
        db.upsert_message(&msg).unwrap();
    }
    let new = NewScheduled {
        id: "sch_1".into(),
        connection_id: "acc".into(),
        connector: "slack".into(),
        conversation_id: Some("c".into()),
        target: "c".into(),
        reply_to: None,
        in_thread: false,
        reply_address: None,
        names: Vec::new(),
        content: crate::scheduled::ScheduledContent::text_only("any news?"),
        held_by: HeldBy::Void,
        service_id: None,
        unless_reply: true,
        send_at: 5_000,
    };
    db.insert_scheduled(&new, 100).unwrap();
    assert_eq!(db.prune_messages_before(4_000).unwrap().messages_deleted, 2);

    let due = ClaimFor::Due { max_late: 60 };
    let claim = db.claim_scheduled("sch_1", "daemon-a", due, 5_000).unwrap();
    assert!(matches!(claim, Claim::Replied(_)), "{claim:?}");
    assert_eq!(db.prune_messages_before(4_000).unwrap().messages_deleted, 1);
}
