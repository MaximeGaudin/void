use super::fixtures::*;
use super::*;

#[test]
fn upsert_message_reports_new_then_existing_and_updates() {
    let db = test_db();
    db.upsert_conversation(&make_conversation("c", "test-slack", "C"))
        .unwrap();
    let mut m = make_message("m", "c", "test-slack", "first", 1);
    assert!(!db.message_exists("test-slack", "ext-m").unwrap());
    assert!(db.upsert_message(&m).unwrap(), "first upsert is new");
    assert!(db.message_exists("test-slack", "ext-m").unwrap());

    m.body = Some("edited".into());
    m.sender_avatar_url = None;
    assert!(
        !db.upsert_message(&m).unwrap(),
        "second upsert is an update"
    );
    assert_eq!(
        db.get_message("m").unwrap().unwrap().body.as_deref(),
        Some("edited")
    );
}

#[test]
fn concurrent_upserts_of_one_message_report_new_once() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("void.db");
    let setup = Database::open(&path).unwrap();
    setup
        .upsert_conversation(&make_conversation("c", "test-slack", "C"))
        .unwrap();

    let handles: Vec<_> = (0..4)
        .map(|_| {
            let path = path.clone();
            std::thread::spawn(move || {
                let db = Database::open(&path).unwrap();
                let m = make_message("m", "c", "test-slack", "hi", 1);
                (0..5)
                    .map(|_| db.upsert_message(&m).unwrap())
                    .filter(|new| *new)
                    .count()
            })
        })
        .collect();
    let news: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
    assert_eq!(news, 1, "exactly one handle sees the message as new");
}

#[test]
fn resync_keeps_local_file_state_in_metadata() {
    let db = test_db();
    db.upsert_conversation(&make_conversation("c", "test-slack", "C"))
        .unwrap();
    let server = serde_json::json!({
        "files": [
            {"id": "F1", "url_private": "https://files.slack.com/1"},
            {"id": "F2", "url_private": "https://files.slack.com/2"}
        ],
        "reactions": [{"name": "eyes"}]
    });
    let mut m = make_message("m", "c", "test-slack", "x", 1);
    m.metadata = Some(server.clone());
    db.upsert_message(&m).unwrap();

    // void caches F1 and gives up on F2.
    let mut local = server.clone();
    local["files"][0]["local_path"] = "/cache/F1".into();
    local["files"][1]["download_skipped"] = true.into();
    db.update_message_metadata("m", &local).unwrap();

    // The connector re-syncs the message (edit): fresh server metadata, files
    // in another order, reactions removed.
    let mut resync = m.clone();
    resync.body = Some("edited".into());
    resync.sender_name = None;
    resync.metadata = Some(serde_json::json!({
        "files": [
            {"id": "F2", "url_private": "https://files.slack.com/2"},
            {"id": "F1", "url_private": "https://files.slack.com/1"}
        ],
        "reactions": []
    }));
    assert!(!db.upsert_message(&resync).unwrap());

    let stored = db.get_message("m").unwrap().unwrap();
    let meta = stored.metadata.unwrap();
    assert_eq!(meta["files"][1]["local_path"], "/cache/F1");
    assert_eq!(meta["files"][0]["download_skipped"], true);
    assert!(
        meta.get("reactions").is_none(),
        "server data is still replaced"
    );
    assert_eq!(stored.body.as_deref(), Some("edited"));
    assert_eq!(
        stored.sender_name.as_deref(),
        Some("Test Sender"),
        "a missing sender name does not erase the known one"
    );
    assert!(db
        .messages_pending_file_download("test-slack", "slack", 10)
        .unwrap()
        .is_empty());
}

#[test]
fn fresh_local_keys_win_over_stored_ones() {
    let db = test_db();
    db.upsert_conversation(&make_conversation("c", "test-slack", "C"))
        .unwrap();
    let mut m = make_message("m", "c", "test-slack", "x", 1);
    m.metadata = Some(serde_json::json!({"files": [{"id": "F1", "local_path": "/old"}]}));
    db.upsert_message(&m).unwrap();
    m.metadata = Some(serde_json::json!({"files": [{"id": "F1", "local_path": "/new"}]}));
    db.upsert_message(&m).unwrap();
    let meta = db.get_message("m").unwrap().unwrap().metadata.unwrap();
    assert_eq!(meta["files"][0]["local_path"], "/new");
}

/// DB-03: an upsert never moves another conversation's message: a second
/// message with the same native id in another conversation leaves the
/// stored one (text, conversation) untouched.
#[test]
fn upsert_does_not_overwrite_a_message_of_another_conversation() {
    let db = test_db();
    db.upsert_conversation(&make_conversation("a", "test-slack", "A"))
        .unwrap();
    db.upsert_conversation(&make_conversation("b", "test-slack", "B"))
        .unwrap();
    let first = make_message("m-a", "a", "test-slack", "in A", 1);
    let mut second = make_message("m-b", "b", "test-slack", "in B", 2);
    second.external_id = first.external_id.clone();

    assert!(db.upsert_message(&first).unwrap());
    assert!(!db.upsert_message(&second).unwrap());
    let stored = db
        .find_message_by_external_id("test-slack", &first.external_id)
        .unwrap()
        .unwrap();
    assert_eq!(stored.conversation_id, "a");
    assert_eq!(stored.body.as_deref(), Some("in A"));
}

/// Reactions written by several processes at once are all kept, and a re-sync
/// that says nothing about them (or read them too early) keeps them too.
#[test]
fn concurrent_reactions_are_all_stored() {
    use crate::reactions::ReactionChange;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("void.db");
    let db = Database::open(&path).unwrap();
    db.upsert_conversation(&make_conversation("c", "test-slack", "C"))
        .unwrap();
    let m = make_message("m", "c", "test-slack", "x", 1);
    db.upsert_message(&m).unwrap();

    let writers: Vec<_> = (0..8)
        .map(|i| {
            let path = path.clone();
            std::thread::spawn(move || {
                let change = ReactionChange::Named {
                    name: "eyes".into(),
                    user: format!("U{i}"),
                    is_from_me: Some(i == 0),
                    added: true,
                    changed: true,
                };
                let db = Database::open(&path).unwrap();
                assert!(db.apply_reaction_change("m", &change).unwrap());
                assert!(!db.apply_reaction_change("missing", &change).unwrap());
            })
        })
        .collect();
    for writer in writers {
        writer.join().unwrap();
    }
    let reaction = |db: &Database| {
        db.get_message("m").unwrap().unwrap().metadata.unwrap()["reactions"][0].clone()
    };
    assert_eq!(reaction(&db)["count"], 8);
    assert_eq!(reaction(&db)["users"].as_array().unwrap().len(), 8);
    assert_eq!(reaction(&db)["is_from_me"], true);

    let mut resync = m.clone();
    resync.metadata = None;
    db.upsert_message(&resync).unwrap();
    assert_eq!(reaction(&db)["count"], 8);
    resync.metadata = Some(serde_json::json!({"reactions": []}));
    resync.synced_at = Some(1);
    db.upsert_message(&resync).unwrap();
    assert_eq!(reaction(&db)["count"], 8, "read before the reactions");
}

/// CH-27: a message synced again keeps count of the failed downloads.
#[test]
fn a_resync_keeps_the_state_of_downloads() {
    let db = test_db();
    db.upsert_conversation(&make_conversation("c", "test-slack", "x"))
        .unwrap();
    let mut m = make_message("m", "c", "test-slack", "x", 1);
    let state = serde_json::json!({"id": "F1", "download_attempts": 3,
        "download_skipped": true, "download_skip_reason": "failed"});
    m.metadata = Some(serde_json::json!({ "files": [state] }));
    db.upsert_message(&m).unwrap();
    m.metadata = Some(serde_json::json!({"files": [{"id": "F1"}]}));
    db.upsert_message(&m).unwrap();
    let stored = db.get_message("m").unwrap().unwrap().metadata.unwrap();
    assert_eq!(stored["files"][0], state);
}
