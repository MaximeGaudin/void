use super::fixtures::*;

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

    let pruned = db.prune_messages_before(2_000).unwrap();

    assert_eq!(pruned.messages_deleted, 2);
    assert_eq!(pruned.conversations_deleted, 1);
    assert_eq!(pruned.file_paths, vec!["/tmp/void-old.jpg".to_string()]);

    assert!(db.get_message("old").unwrap().is_none());
    assert!(db.get_message("gmail-old").unwrap().is_none());
    assert!(db.get_conversation("gmail").unwrap().is_none());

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

fn hook_log(db: &crate::db::Database, started_at: i64, message_id: &str) {
    db.insert_hook_log(&crate::hooks::HookLogInsert {
        hook_name: "triage",
        trigger_type: "new_message",
        started_at,
        duration_ms: 5,
        success: true,
        result: None,
        error: None,
        message_id: Some(message_id),
        input_prompt: Some("secret message body"),
        raw_output: Some("agent transcript"),
    })
    .unwrap();
}

#[test]
fn prune_deletes_old_hook_logs_and_orphaned_snoozes() {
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
    db.snooze_message(&old, 1, 9_999).unwrap(); // message pruned -> dropped
    db.snooze_message(&fresh, 1, 9_999).unwrap(); // kept
    db.snooze_message(&ctx_old, 1, 9_999).unwrap(); // whole group pruned -> dropped
    db.snooze_message(&ctx_live_a, 1, 9_999).unwrap(); // group still has ctx-b -> kept
    hook_log(&db, 50, "old");
    hook_log(&db, 150, "fresh");

    let pruned = db.prune_messages_before(100).unwrap();

    assert_eq!(pruned.hook_logs_deleted, 1);
    let logs = db.list_hook_logs(10).unwrap();
    assert_eq!(logs.len(), 1);
    assert!(logs.iter().all(|l| l.started_at >= 100));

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
