//! What is read, what is not, and what void does not know.

use super::fixtures::*;
use super::*;
use crate::models::{Conversation, Message};
use crate::remote_changes::{ChangeKind, NewChange};

const CONV: &str = "c";

fn db_with(connector: &str, unread: Option<i64>) -> Database {
    let db = test_db();
    let conv = Conversation {
        connector: connector.into(),
        unread_count: unread,
        ..make_conversation(CONV, "conn", "ext-c")
    };
    db.upsert_conversation(&conv).unwrap();
    db
}

fn message(connector: &str, n: i64) -> Message {
    Message {
        connector: connector.into(),
        external_id: format!("C:{n}"),
        ..make_message(&format!("m{n}"), CONV, "conn", "x", n)
    }
}

fn store(db: &Database, connector: &str, numbers: impl IntoIterator<Item = i64>) {
    for n in numbers {
        db.upsert_message(&message(connector, n)).unwrap();
    }
}

fn at(external_id: &str, timestamp: i64) -> ReadPlace<'_> {
    ReadPlace {
        external_id,
        timestamp,
    }
}

fn count(db: &Database) -> Option<i64> {
    db.get_conversation(CONV).unwrap().unwrap().unread_count
}

fn read(db: &Database, id: &str) -> Option<bool> {
    db.get_message_exact(id).unwrap().unwrap().is_read
}

#[test]
fn unknown_is_not_zero() {
    let db = db_with("slack", None);
    store(&db, "slack", [1, 2]);
    assert_eq!((count(&db), read(&db, "m1")), (None, None));

    // Reading up to the first says nothing of the second.
    assert!(db.mark_read_up_to(CONV, at("C:1", 1)).unwrap());
    assert_eq!((count(&db), read(&db, "m2")), (None, None));
    assert_eq!(read(&db, "m1"), Some(true));
    assert!(db.mark_read_up_to(CONV, at("C:2", 2)).unwrap());
    assert_eq!((count(&db), read(&db, "m2")), (Some(0), Some(true)));

    store(&db, "slack", [3]);
    assert_eq!((count(&db), read(&db, "m3")), (Some(1), Some(false)));
}

#[test]
fn an_older_event_does_not_bring_anything_back() {
    for connector in ["slack", "whatsapp"] {
        let db = db_with(connector, Some(0));
        store(&db, connector, 9..=11);
        assert_eq!(count(&db), Some(3));
        db.mark_read_up_to(CONV, at("C:10", 10)).unwrap();
        assert_eq!(count(&db), Some(1), "{connector}");
        assert!(!db.mark_read_up_to(CONV, at("C:9", 9)).unwrap());
        assert_eq!(count(&db), Some(1), "{connector}");
        // Twice is once.
        assert!(!db.mark_read_up_to(CONV, at("C:10", 10)).unwrap());

        // Read elsewhere before void got it.
        db.mark_read_up_to(CONV, at("C:20", 20)).unwrap();
        store(&db, connector, [15, 21]);
        assert_eq!(read(&db, "m15"), Some(true), "{connector}");
        assert_eq!((count(&db), read(&db, "m21")), (Some(1), Some(false)));
    }
}

/// The Slack catch-up runs after each reconnect, newest first, and reads the
/// last two days again.
#[test]
fn reading_the_history_again_changes_nothing() {
    let db = db_with("slack", Some(0));
    store(&db, "slack", [10, 12]);
    db.mark_read_up_to(CONV, at("C:12", 12)).unwrap();
    store(&db, "slack", [13]);
    assert_eq!(count(&db), Some(1));

    // 11 was missed, and is older than what was read since.
    store(&db, "slack", [13, 12, 11, 10]);
    assert_eq!(count(&db), Some(1));
    assert_eq!(read(&db, "m13"), Some(false));
    for id in ["m10", "m11", "m12"] {
        assert_eq!(read(&db, id), Some(true), "{id}");
    }
    db.mark_read_up_to(CONV, at("C:13", 13)).unwrap();
    store(&db, "slack", [14, 13, 12]);
    assert_eq!((count(&db), read(&db, "m13")), (Some(1), Some(true)));
}

#[test]
fn own_deleted_and_thread_messages_are_not_counted() {
    let db = db_with("slack", Some(0));
    store(&db, "slack", [1]);
    let mine = Message {
        is_from_me: Some(true),
        ..message("slack", 2)
    };
    let in_thread = Message {
        reply_to_id: Some("m1".into()),
        ..message("slack", 3)
    };
    let root = Message {
        reply_to_id: Some("m4".into()),
        ..message("slack", 4)
    };
    for m in [mine, in_thread, root] {
        db.upsert_message(&m).unwrap();
    }
    assert_eq!(count(&db), Some(2));
    assert_eq!(read(&db, "m2"), Some(true));
    assert_eq!(read(&db, "m3"), None);

    db.mark_message_deleted("m4", 5).unwrap();
    db.mark_message_deleted("m4", 5).unwrap();
    assert_eq!((count(&db), read(&db, "m4")), (Some(1), None));
    assert_eq!(db.newest_message(CONV, false).unwrap().unwrap().id, "m2");
    assert_eq!(db.newest_message(CONV, true).unwrap().unwrap().id, "m1");
}

#[test]
fn a_count_of_the_service_is_for_the_newest_messages() {
    let db = db_with("telegram", None);
    store(&db, "telegram", 1..=4);
    db.set_unread_count(CONV, 2).unwrap();
    assert_eq!(count(&db), Some(2));
    let states: Vec<_> = (1..=4).map(|n| read(&db, &format!("m{n}"))).collect();
    assert_eq!(states, [Some(true), Some(true), Some(false), Some(false)]);

    store(&db, "telegram", [5]);
    assert_eq!(count(&db), Some(3));
    // More than void stored.
    db.set_unread_count(CONV, 9).unwrap();
    assert_eq!((count(&db), read(&db, "m1")), (Some(9), Some(false)));
    db.mark_read_up_to(CONV, at("C:4", 4)).unwrap();
    assert_eq!(count(&db), Some(1));
    db.set_unread_count(CONV, 0).unwrap();
    assert_eq!((count(&db), read(&db, "m5")), (Some(0), Some(true)));
}

#[test]
fn unread_from_a_message_on() {
    let db = db_with("slack", Some(0));
    store(&db, "slack", 1..=3);
    db.mark_read_up_to(CONV, at("C:3", 3)).unwrap();
    assert!(db.mark_unread_from(CONV, at("C:2", 2)).unwrap());
    assert_eq!((count(&db), read(&db, "m1")), (Some(2), Some(true)));
    assert_eq!(read(&db, "m2"), Some(false));
    // And read again.
    db.mark_read_up_to(CONV, at("C:3", 3)).unwrap();
    assert_eq!(count(&db), Some(0));
    db.mark_unread_from(CONV, at("C:1", 1)).unwrap();
    assert_eq!(count(&db), Some(3));
}

/// Slack is asked where the user is; the answer can be older than what the
/// user did in void meanwhile.
#[test]
fn a_service_place_goes_back_only_when_void_did_not_move() {
    let db = db_with("slack", Some(0));
    store(&db, "slack", 1..=3);
    db.follow_read_up_to(CONV, at("C:3", 0), None, 0).unwrap();
    assert_eq!(count(&db), Some(0));

    let before = db.known_read_up_to(CONV).unwrap();
    db.follow_read_up_to(CONV, at("C:1", 0), before.as_deref(), 0)
        .unwrap();
    assert_eq!(count(&db), Some(2), "marked unread in the app");

    let before = db.known_read_up_to(CONV).unwrap();
    db.mark_read_up_to(CONV, at("C:3", 3)).unwrap();
    assert!(!db
        .follow_read_up_to(CONV, at("C:1", 0), before.as_deref(), 0)
        .unwrap());
    assert_eq!(count(&db), Some(0));
}

#[test]
fn message_by_message() {
    let db = db_with("gmail", None);
    for (n, is_read) in [(1, true), (2, false), (3, false)] {
        db.upsert_message(&Message {
            is_read: Some(is_read),
            ..message("gmail", n)
        })
        .unwrap();
    }
    assert_eq!(count(&db), None);
    db.recount_unread(CONV).unwrap();
    assert_eq!(count(&db), Some(2));
    assert!(db.set_message_read("m2", true).unwrap());
    assert!(!db.set_message_read("m2", true).unwrap());
    assert_eq!((count(&db), read(&db, "m3")), (Some(1), Some(false)));
    // An upsert of the conversation or of a message says nothing.
    let mut conv = db.get_conversation(CONV).unwrap().unwrap();
    conv.unread_count = None;
    db.upsert_conversation(&conv).unwrap();
    store(&db, "gmail", [3]);
    assert_eq!((count(&db), read(&db, "m3")), (Some(1), Some(false)));
}

fn read_wish(up_to: i64) -> NewChange {
    NewChange {
        conversation_id: CONV.into(),
        connection_id: "conn".into(),
        external_id: "ext-c".into(),
        kind: ChangeKind::Read,
        data: Some(serde_json::json!({ "up_to": up_to })),
        archived_up_to: up_to,
        from_inbox: false,
        reaction: None,
    }
}

/// A read mark that waits does not take the place of an archive, holds the
/// count of the service off, and ends when a message it does not cover comes.
#[test]
fn a_waiting_read_mark() {
    let db = db_with("linkedin", Some(0));
    store(&db, "linkedin", [1, 2]);
    db.mark_read_up_to(CONV, at("", 2)).unwrap();
    let archive = NewChange {
        kind: ChangeKind::Archive,
        ..read_wish(2)
    };
    db.mark_message_archived_with_context("m1").unwrap();
    db.mark_message_archived_with_context("m2").unwrap();
    db.request_change(&archive, Some(100), 10).unwrap();
    db.request_change(&read_wish(2), Some(100), 10).unwrap();
    assert_eq!(db.remote_changes("conn").unwrap().len(), 2);
    assert!(db.remote_change(CONV).unwrap().unwrap().kind == ChangeKind::Archive);

    assert!(!db.set_unread_count(CONV, 2).unwrap());
    assert_eq!(count(&db), Some(0));

    // History: covered.
    store(&db, "linkedin", [0]);
    assert!(db.read_change(CONV).unwrap().is_some());
    store(&db, "linkedin", [3]);
    assert!(db.read_change(CONV).unwrap().is_none());
    assert_eq!(count(&db), Some(1));
    db.set_unread_count(CONV, 3).unwrap();
    assert_eq!(count(&db), Some(3));
}

#[test]
fn a_read_mark_for_a_whole_conversation_does_not_cover_a_newer_message() {
    let db = db_with("linkedin", Some(0));
    store(&db, "linkedin", [1, 2]);
    db.mark_read_up_to(CONV, at("", 1)).unwrap();
    let requested = db.request_change(&read_wish(1), None, 10).unwrap();
    assert!(matches!(requested, Requested::Overtaken));
    assert!(db.read_change(CONV).unwrap().is_none());
}

#[test]
fn merged_and_moved_messages_take_their_state_along() {
    let db = db_with("whatsapp", Some(0));
    let other = Conversation {
        connector: "whatsapp".into(),
        unread_count: Some(0),
        ..make_conversation("d", "conn", "ext-d")
    };
    db.upsert_conversation(&other).unwrap();
    store(&db, "whatsapp", [1, 2, 3]);
    db.mark_read_up_to(CONV, at("", 1)).unwrap();
    assert!(db.move_message("m3", "d").unwrap());
    assert_eq!(count(&db), Some(1));
    assert!(db.merge_conversation("d", CONV).unwrap());
    assert_eq!(count(&db), Some(2));
}

#[test]
fn unread_lists() {
    let db = db_with("slack", None);
    store(&db, "slack", [1]);
    let mut quiet = make_conversation("quiet", "conn", "ext-q");
    quiet.unread_count = Some(0);
    db.upsert_conversation(&quiet).unwrap();
    let conversations = |db: &Database| {
        let page = db.list_conversations_paginated(None, None, 10, 0, true, true);
        page.unwrap().1
    };
    let messages = |db: &Database| {
        let page = db.inbox_page(None, None, 10, 0, false, true, true, true);
        page.unwrap().1
    };
    assert_eq!((conversations(&db), messages(&db)), (0, 0));
    db.mark_unread_from(CONV, at("C:1", 1)).unwrap();
    assert_eq!((conversations(&db), messages(&db)), (1, 1));
    db.mark_read_up_to(CONV, at("C:1", 1)).unwrap();
    assert_eq!((conversations(&db), messages(&db)), (0, 0));

    // The last message of a thread stands for it.
    for (n, is_read) in [(5, false), (6, true)] {
        db.upsert_message(&Message {
            is_read: Some(is_read),
            context_id: Some("thread".into()),
            ..message("gmail", n)
        })
        .unwrap();
    }
    db.set_message_read("m6", true).unwrap();
    db.set_message_read("m5", false).unwrap();
    assert_eq!(messages(&db), 1);
}

/// A hook restricted to a connection changes nothing elsewhere.
#[test]
fn a_scoped_handle_cannot_touch_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("void.db");
    let db = Database::open(&path).unwrap();
    for conn in ["mine", "other"] {
        let conv = Conversation {
            unread_count: Some(0),
            ..make_conversation(conn, conn, "e")
        };
        db.upsert_conversation(&conv).unwrap();
        let m = make_message(&format!("{conn}-1"), conn, conn, "x", 1);
        db.upsert_message(&m).unwrap();
    }
    let scoped = Database::open(&path).unwrap();
    scoped.restrict_to_connections(&["mine".into()]).unwrap();
    for (conv, expected) in [("mine", Some(0)), ("other", Some(1))] {
        let message = format!("{conv}-1");
        let place = format!("ext-{message}");
        scoped.mark_read_up_to(conv, at(&place, 1)).unwrap();
        scoped.set_message_read(&message, true).unwrap();
        scoped.set_unread_count(conv, 0).unwrap();
        scoped.recount_unread(conv).unwrap();
        let stored = db.get_conversation(conv).unwrap().unwrap();
        assert_eq!(stored.unread_count, expected, "{conv}");
    }
    scoped
        .mark_unread_from("mine", at("ext-mine-1", 1))
        .unwrap();
    let stored = db.get_conversation("mine").unwrap().unwrap();
    assert_eq!(stored.unread_count, Some(1));
}
