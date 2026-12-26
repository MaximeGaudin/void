//! Edits and deletions made on the service: the row stays, what it said does
//! not come back.

use std::sync::Arc;

use super::fixtures::*;
use super::*;
use crate::models::Message;
use crate::reactions::ReactionChange;
use serde_json::json;

const CONN: &str = "wa";

fn db() -> Database {
    let db = test_db();
    db.upsert_conversation(&make_conversation("c1", CONN, "chat"))
        .unwrap();
    db
}

fn msg(id: &str, body: &str, ts: i64) -> Message {
    let mut m = make_message(id, "c1", CONN, body, ts);
    m.sender = "bob".into();
    m.context_id = Some("ctx".into());
    m
}

fn get(db: &Database, id: &str) -> Message {
    db.get_message(id).unwrap().unwrap()
}

fn inbox(db: &Database) -> Vec<String> {
    let (rows, total) = db
        .recent_messages_paginated(None, None, 50, 0, false, false, true)
        .unwrap();
    assert_eq!(rows.len() as i64, total);
    rows.into_iter().map(|m| m.id).collect()
}

fn target(external_id: &str) -> ChangeTarget<'_> {
    ChangeTarget {
        connection_id: CONN,
        external_id,
        conversation_id: "c1",
    }
}

fn person(ids: &[&str]) -> ChangeAuthor {
    ChangeAuthor::Person {
        ids: ids.iter().map(|s| s.to_string()).collect(),
        is_me: false,
    }
}

fn edit(body: &str, at: i64) -> MessageChange {
    MessageChange::Edited {
        body: body.into(),
        at,
        mentions: None,
    }
}

#[test]
fn an_edit_keeps_the_row_and_no_older_version_comes_back() {
    let db = db();
    let original = msg("m1", "v1", 100);
    db.upsert_message(&original).unwrap();
    assert_eq!(
        db.mark_message_edited("m1", "v2", 150).unwrap(),
        ChangeOutcome::Applied
    );
    for (body, at) in [("v2", 150), ("late v1.5", 140)] {
        assert_eq!(
            db.mark_message_edited("m1", body, at).unwrap(),
            ChangeOutcome::Unchanged
        );
    }
    assert!(!db.upsert_message(&original).unwrap());
    let stored = get(&db, "m1");
    assert_eq!(stored.body.as_deref(), Some("v2"));
    assert_eq!(stored.edited_at(), Some(150));

    // The service's own newer version wins.
    let mut newer = msg("m1", "v3", 100);
    newer.metadata = Some(json!({ "edited_at": 160 }));
    db.upsert_message(&newer).unwrap();
    assert_eq!(get(&db, "m1").body.as_deref(), Some("v3"));

    let json = serde_json::to_value(get(&db, "m1")).unwrap();
    assert_eq!(json["edited_at"], "1970-01-01T00:02:40Z");
    assert_eq!(json["deleted_at"], serde_json::Value::Null);
    assert_eq!(json["metadata"]["edited_at"], 160);
    let read: Message = serde_json::from_value(json).unwrap();
    assert_eq!((read.edited_at(), read.timestamp), (Some(160), 100));
}

#[test]
fn a_deletion_leaves_an_empty_row_for_good() {
    let dir = tempfile::tempdir().unwrap();
    let [own, shared] = ["own.pdf", "shared.pdf"].map(|name| {
        let path = dir.path().join(name);
        std::fs::write(&path, "x").unwrap();
        path.to_string_lossy().into_owned()
    });
    let db = db();
    let mut original = msg("m1", "secret", 100);
    original.media_type = Some("document".into());
    original.is_saved = true;
    original.metadata = Some(json!({
        "is_from_me": true, "channel_id": "C1", "file_name": "secret.pdf",
        "files": [{"local_path": own}, {"local_path": shared}],
        "reactions": [{"emoji": "x"}],
    }));
    let mut other = msg("m2", "same file", 101);
    other.metadata = Some(json!({ "files": [{"local_path": shared}] }));
    db.upsert_message(&original).unwrap();
    db.upsert_message(&other).unwrap();

    assert_eq!(
        db.mark_message_deleted("m1", 200).unwrap(),
        ChangeOutcome::Applied
    );
    assert_eq!(
        db.mark_message_deleted("m1", 300).unwrap(),
        ChangeOutcome::Unchanged
    );
    assert_eq!(
        db.mark_message_deleted("nope", 300).unwrap(),
        ChangeOutcome::NotFound
    );
    assert!(!std::path::Path::new(&own).exists());
    assert!(std::path::Path::new(&shared).exists());

    // Neither a resync, an edit, a reaction nor a late download adds to it.
    assert!(!db.upsert_message(&original).unwrap());
    let late = edit("secret again", 400);
    db.apply_message_change(target("ext-m1"), &ChangeAuthor::Trusted, &late)
        .unwrap();
    db.mark_message_edited("m1", "secret again", 400).unwrap();
    let reaction = ReactionChange::All {
        reactions: vec![json!({ "emoji": "x" })],
    };
    assert!(!db.apply_reaction_change("m1", &reaction).unwrap());
    assert!(!db
        .update_message_metadata("m1", &json!({ "a": 1 }))
        .unwrap());

    let stored = get(&db, "m1");
    assert_eq!((stored.body, stored.media_type), (None, None));
    assert!(!stored.is_saved);
    assert_eq!(
        stored.metadata.unwrap(),
        json!({ "is_from_me": true, "channel_id": "C1", "deleted_at": 200 })
    );
    let pruned = db.prune_messages_before(101).unwrap();
    assert_eq!(pruned.messages_deleted, 1);
}

#[test]
fn a_tombstone_is_not_in_the_inbox_nor_in_the_search() {
    let db = db();
    db.upsert_message(&msg("m1", "first", 100)).unwrap();
    db.upsert_message(&msg("m2", "last", 200)).unwrap();
    assert_eq!(inbox(&db), ["m2"]);

    // The last message goes: the one before it stands for the thread.
    db.mark_message_deleted("m2", 210).unwrap();
    assert_eq!(inbox(&db), ["m1"]);
    let (all, _) = db
        .list_messages_paginated("c1", 50, 0, None, None, true)
        .unwrap();
    assert_eq!(all[0].id, "m1");

    // Nothing left to handle, even if the thread is brought back.
    db.mark_message_deleted("m1", 220).unwrap();
    assert!(inbox(&db).is_empty());
    db.unarchive_message_with_context("m1").unwrap();
    db.unarchive_message_with_context("m2").unwrap();
    assert!(!get(&db, "m1").is_archived);
    assert!(inbox(&db).is_empty());
    assert!(!db
        .mark_message_archived_with_context("m1")
        .unwrap()
        .is_empty());

    // Still readable in its conversation, by sender name found nowhere.
    let (all, _) = db
        .list_messages_paginated("c1", 50, 0, None, None, true)
        .unwrap();
    assert_eq!((all.len(), all[0].id.as_str()), (1, "m2"));
    for query in ["last", "bob", "Test"] {
        assert!(db
            .search_messages(query, None, None, 50, true)
            .unwrap()
            .is_empty());
    }
    // Nor by filters alone.
    let by_sender = SearchFilter {
        from: Some("bob"),
        include_muted: true,
        ..Default::default()
    };
    assert_eq!(db.search(&by_sender, 50, 0).unwrap().total, 0);
    db.upsert_message(&msg("m3", "new", 300)).unwrap();
    assert_eq!(db.search(&by_sender, 50, 0).unwrap().total, 1);
}

#[test]
fn a_message_without_context_or_metadata_is_not_a_tombstone() {
    let db = db();
    let mut empty = msg("m1", "", 100);
    empty.body = None;
    empty.metadata = None;
    empty.context_id = None;
    db.upsert_message(&empty).unwrap();
    // A service's own `deleted_at` is not ours.
    empty.id = "m2".into();
    empty.external_id = "ext-m2".into();
    empty.metadata = Some(json!({ "deleted_at": null }));
    db.upsert_message(&empty).unwrap();
    assert_eq!(inbox(&db).len(), 2);
}

#[test]
fn a_snooze_ends_with_the_last_message_of_its_group() {
    let db = db();
    db.upsert_message(&msg("m1", "a", 100)).unwrap();
    db.upsert_message(&msg("m2", "b", 200)).unwrap();
    db.snooze_message(&get(&db, "m2"), 1, 9_999).unwrap();
    db.mark_message_archived_with_context("m2").unwrap();
    db.mark_message_deleted("m2", 210).unwrap();
    assert_eq!(db.list_active_snoozes().unwrap().len(), 1);
    // Written and deleted while the thread sleeps: it does not wake it.
    db.apply_message_change(
        target("ext-m3"),
        &ChangeAuthor::Trusted,
        &MessageChange::Deleted { at: 310 },
    )
    .unwrap();
    db.upsert_message(&msg("m3", "c", 300)).unwrap();
    assert!(db.snoozes_to_wake(500).unwrap().is_empty());
    db.mark_message_deleted("m1", 210).unwrap();
    assert!(db.list_active_snoozes().unwrap().is_empty());
}

#[test]
fn a_change_waits_for_its_message_and_for_its_author() {
    let db = db();
    let apply = |id: &str, author: &ChangeAuthor, change: &MessageChange| {
        db.apply_message_change(target(id), author, change).unwrap()
    };
    let bob = person(&["bob@lid", "bob"]);
    let mallory = person(&["mallory"]);
    assert_eq!(
        apply("ext-m1", &bob, &edit("v3", 300)),
        ChangeOutcome::Waiting
    );
    apply("ext-m1", &bob, &edit("v2", 200));
    apply("ext-m1", &mallory, &edit("hacked", 900));
    assert!(db.upsert_message(&msg("m1", "v1", 100)).unwrap());
    let stored = get(&db, "m1");
    assert_eq!(stored.body.as_deref(), Some("v3"));
    assert_eq!(stored.edited_at(), Some(300));

    apply("ext-m2", &bob, &MessageChange::Deleted { at: 300 });
    apply("ext-m2", &bob, &edit("v2", 400));
    apply("ext-m3", &mallory, &MessageChange::Deleted { at: 300 });
    let new = db
        .upsert_messages(&[msg("m2", "v1", 100), msg("m3", "v1", 100)])
        .unwrap();
    assert_eq!(new, [true, true]);
    assert_eq!(get(&db, "m2").deleted_at(), Some(300));
    assert!(!get(&db, "m3").is_deleted());
    assert!(db.list_sync_states().unwrap().is_empty(), "all consumed");

    // Stored: refused from somebody else, or for another conversation.
    assert_eq!(
        apply("ext-m3", &mallory, &edit("hacked", 400)),
        ChangeOutcome::Refused
    );
    let elsewhere = ChangeTarget {
        conversation_id: "c2",
        ..target("ext-m3")
    };
    assert_eq!(
        db.apply_message_change(elsewhere, &ChangeAuthor::Trusted, &edit("x", 400))
            .unwrap(),
        ChangeOutcome::Refused
    );
}

#[test]
fn my_messages_are_mine_only() {
    let mut mine = msg("m1", "x", 1);
    mine.sender = "me@lid".into();
    mine.metadata = Some(json!({ "is_from_me": true }));
    let me = ChangeAuthor::Person {
        ids: vec!["me@pn".into()],
        is_me: true,
    };
    assert!(me.may_change(&mine));
    assert!(!person(&["me@lid"]).may_change(&mine));
    assert!(!me.may_change(&msg("m2", "x", 1)));
}

#[test]
fn what_waits_is_bounded_and_goes_with_the_connection() {
    let db = db();
    for n in 0..520 {
        let id = format!("ext-{n}");
        db.apply_message_change(target(&id), &person(&["bob"]), &edit("x", 1))
            .unwrap();
    }
    let waiting = db.list_sync_states().unwrap();
    assert_eq!(waiting.len(), 500);
    assert!(!waiting
        .iter()
        .any(|(_, key, _)| key.starts_with("ext-0\u{1}")));
    assert!(waiting
        .iter()
        .any(|(_, key, _)| key.starts_with("ext-519\u{1}")));
    // Too old: dropped by the next one.
    db.conn()
        .unwrap()
        .execute(
            "UPDATE sync_state SET value = json_set(value, '$.queued_at', 1)",
            [],
        )
        .unwrap();
    db.apply_message_change(target("new"), &person(&["bob"]), &edit("x", 1))
        .unwrap();
    assert_eq!(db.list_sync_states().unwrap().len(), 1);
    db.clear_connection_data(CONN).unwrap();
    assert!(db.list_sync_states().unwrap().is_empty());
}

/// A hook limited to other connections cannot touch the message.
#[test]
fn a_restricted_handle_changes_its_own_connections_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("void.db");
    let full = Database::open(&path).unwrap();
    full.upsert_conversation(&make_conversation("c1", CONN, "chat"))
        .unwrap();
    full.upsert_message(&msg("m1", "text", 100)).unwrap();
    let restricted = |ids: &[&str]| {
        let db = Database::open(&path).unwrap();
        let ids: Vec<String> = ids.iter().map(|s| s.to_string()).collect();
        db.restrict_to_connections(&ids).unwrap();
        db
    };
    let other = restricted(&["other"]);
    assert_eq!(
        other.mark_message_deleted("m1", 1).unwrap(),
        ChangeOutcome::NotFound
    );
    assert_eq!(
        restricted(&[CONN])
            .mark_message_edited("m1", "v2", 1)
            .unwrap(),
        ChangeOutcome::Applied
    );
    assert_eq!(
        restricted(&[CONN]).mark_message_deleted("m1", 1).unwrap(),
        ChangeOutcome::Applied
    );
    assert!(get(&full, "m1").is_deleted());
}

/// Two processes: the edit is not lost to a writer of the metadata.
#[test]
fn concurrent_changes_are_all_kept() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("void.db");
    let db = Database::open(&path).unwrap();
    db.upsert_conversation(&make_conversation("c1", CONN, "chat"))
        .unwrap();
    db.upsert_message(&msg("m1", "text", 100)).unwrap();
    let other = Arc::new(Database::open(&path).unwrap());
    let writer = std::thread::spawn({
        let other = Arc::clone(&other);
        move || {
            for n in 0..50 {
                other
                    .edit_message_metadata("m1", |m| m[format!("k{n}")] = json!(n))
                    .unwrap();
            }
        }
    });
    for n in 1..=50 {
        db.mark_message_edited("m1", &format!("v{n}"), n).unwrap();
    }
    writer.join().unwrap();
    let stored = get(&db, "m1");
    assert_eq!(stored.edited_at(), Some(50));
    let metadata = stored.metadata.unwrap();
    assert!((0..50).all(|n| metadata[format!("k{n}")] == n));
}
