//! Cursor pages of a conversation, and the messages of a thread.

use super::fixtures::*;
use super::*;
use crate::models::Message;

fn ids(messages: &[Message]) -> Vec<&str> {
    messages.iter().map(|m| m.id.as_str()).collect()
}

fn add(db: &Database, id: &str, ts: i64) {
    db.upsert_message(&make_message(id, "c", "test-slack", "x", ts))
        .unwrap();
}

fn seeded(messages: &[(&str, i64)]) -> Database {
    let db = test_db();
    for (id, ext) in [("c", "C"), ("other", "O")] {
        db.upsert_conversation(&make_conversation(id, "test-slack", ext))
            .unwrap();
    }
    for (id, ts) in messages {
        add(&db, id, *ts);
    }
    db
}

fn page(db: &Database, at: PageAt<'_>, limit: i64) -> MessagePage {
    db.page_messages("c", at, limit, None, None).unwrap()
}

/// Going back while messages arrive, all of them with the same timestamp, and
/// ids in no useful order: each message is read once.
#[test]
fn going_back_while_messages_arrive_has_no_duplicate_and_no_gap() {
    // Timestamps by groups of four (0, 0, 0, 0, 1, ...), then all the same.
    for (step, per_second) in [(1, 4), (0, 1_000)] {
        let db = seeded(&[]);
        let name = |i: i64| format!("{:03}", (i * 37) % 101);
        for i in 0..50 {
            add(&db, &name(i), i / per_second);
        }
        let expected = {
            let all = page(&db, PageAt::Newest { skip: 0 }, 1_000);
            assert!(!all.has_older && !all.has_newer);
            all.messages
        };
        assert_eq!(expected.len(), 50);

        let mut read = page(&db, PageAt::Newest { skip: 0 }, 7).messages;
        let mut arrived = 50;
        loop {
            let newest = expected.last().unwrap().timestamp;
            add(&db, &name(arrived), newest + step);
            arrived += 1;
            let first = read[0].id.clone();
            let older = page(&db, PageAt::Before(&first), 7);
            assert!(older.has_newer);
            assert_eq!(older.total, arrived);
            let has_older = older.has_older;
            read.splice(0..0, older.messages);
            if !has_older {
                break;
            }
        }
        assert_eq!(ids(&read), ids(&expected));

        // And forward again from the oldest one, the arrivals included.
        let mut forward = vec![read[0].clone()];
        loop {
            let last = forward.last().unwrap().id.clone();
            let newer = page(&db, PageAt::After(&last), 9);
            assert!(newer.has_older);
            forward.extend(newer.messages);
            if !newer.has_newer {
                break;
            }
        }
        assert_eq!(forward.len() as i64, arrived);
        assert_eq!(ids(&forward[..50]), ids(&expected));
    }
}

#[test]
fn around_splits_the_limit_on_both_sides() {
    let db = seeded(&[("a", 1), ("b", 2), ("c1", 3), ("d", 4), ("e", 5)]);
    let p = page(&db, PageAt::Around("c1"), 2);
    assert_eq!(ids(&p.messages), ["b", "c1", "d"]);
    assert!(p.has_older && p.has_newer);
    let p = page(&db, PageAt::Around("a"), 3);
    assert_eq!(ids(&p.messages), ["a", "b", "c1"]);
    assert!(!p.has_older && p.has_newer);
    let p = page(&db, PageAt::Around("e"), 10);
    assert_eq!(ids(&p.messages), ["a", "b", "c1", "d", "e"]);
    assert!(!p.has_older && !p.has_newer);
}

#[test]
fn an_empty_page_says_on_which_side_messages_are() {
    let db = seeded(&[("a", 1), ("b", 2)]);
    let p = page(&db, PageAt::Before("a"), 5);
    assert!(p.messages.is_empty() && !p.has_older && p.has_newer);
    let p = page(&db, PageAt::After("b"), 5);
    assert!(p.messages.is_empty() && p.has_older && !p.has_newer);
    let p = page(&db, PageAt::Newest { skip: 5 }, 5);
    assert!(p.messages.is_empty() && !p.has_older && p.has_newer);
    let empty = db
        .page_messages("other", PageAt::Newest { skip: 0 }, 5, None, None)
        .unwrap();
    assert!(!empty.has_older && !empty.has_newer);
}

#[test]
fn times_limit_what_a_cursor_reaches() {
    let db = seeded(&[("a", 1), ("b", 2), ("c1", 3), ("d", 4)]);
    let p = db
        .page_messages("c", PageAt::Before("d"), 10, Some(2), Some(3))
        .unwrap();
    assert_eq!(ids(&p.messages), ["b", "c1"]);
    assert_eq!(p.total, 2);
    assert!(!p.has_older && !p.has_newer);
}

#[test]
fn a_cursor_that_is_gone_or_elsewhere_is_an_error() {
    let db = seeded(&[("a", 1), ("b", 2)]);
    db.upsert_message(&make_message("x", "other", "test-slack", "x", 1))
        .unwrap();
    let err = |id: &str| {
        db.page_messages("c", PageAt::Before(id), 5, None, None)
            .unwrap_err()
            .to_string()
    };
    assert!(
        err("x").contains("in the conversation other"),
        "{}",
        err("x")
    );
    db.delete_message_by_external_id("test-slack", "ext-a")
        .unwrap();
    assert!(
        err("a").contains("not in the store any more"),
        "{}",
        err("a")
    );
}

/// A page of a long conversation reads one range of the index: no sort, no
/// walk, whichever end it is at.
#[test]
fn pages_of_a_long_conversation_use_the_index() {
    let db = seeded(&[]);
    {
        let conn = db.conn().unwrap();
        conn.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 12000)
             INSERT INTO messages (id, conversation_id, connection_id, connector, external_id,
                                   sender, body, timestamp)
             SELECT 'm' || i, 'c', 'test-slack', 'slack', 'e' || i, 's', 'x', i / 3 FROM n",
        )
        .unwrap();
        for (order, op) in [("DESC", "<"), ("ASC", ">")] {
            let plan: Vec<String> = conn
                .prepare(&format!(
                    "EXPLAIN QUERY PLAN SELECT id FROM messages
                     WHERE conversation_id = 'c' AND (timestamp, rowid) {op} (2000, 6000)
                     ORDER BY timestamp {order}, rowid {order} LIMIT 50"
                ))
                .unwrap()
                .query_map([], |r| r.get(3))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(plan.len(), 1, "{plan:?}");
            assert!(
                plan[0].contains("idx_messages_conv_ts (conversation_id=? AND timestamp"),
                "{plan:?}"
            );
        }
    }
    let newest = page(&db, PageAt::Newest { skip: 0 }, 50);
    assert_eq!(newest.total, 12_000);
    assert_eq!(newest.messages.last().unwrap().id, "m12000");
    assert_eq!(newest.messages[0].id, "m11951");
}

#[test]
fn a_thread_is_its_replies_and_its_first_message() {
    let db = seeded(&[("root", 10), ("between", 11)]);
    for (id, conv, ts) in [
        ("r2", "c", 13),
        ("r1", "c", 12),
        // Same thread id in another channel.
        ("foreign", "other", 12),
    ] {
        let mut m = make_message(id, conv, "test-slack", "x", ts);
        m.context_id = Some("t".into());
        m.reply_to_id = Some("root".into());
        db.upsert_message(&m).unwrap();
    }
    let thread = || db.messages_of_context("c", "t", "root").unwrap();
    assert_eq!(ids(&thread()), ["root", "r1", "r2"]);

    // A first message that knows its thread is listed once, and is no reply.
    let mut root = make_message("root", "c", "test-slack", "x", 10);
    root.context_id = Some("t".into());
    db.upsert_message(&root).unwrap();
    db.conn()
        .unwrap()
        .execute("UPDATE messages SET reply_to_id = id WHERE id = 'root'", [])
        .unwrap();
    assert_eq!(ids(&thread()), ["root", "r1", "r2"]);
    let replies = db.stored_replies(&["t".into(), "none".into()]).unwrap();
    assert_eq!(replies.len(), 2);
    assert_eq!(
        replies[&("c".to_string(), "t".to_string())],
        StoredReplies {
            count: 2,
            last_at: 13
        }
    );
    // A deleted reply stays in the thread, but is no longer counted.
    db.mark_message_deleted("r2", 20).unwrap();
    assert_eq!(ids(&thread()), ["root", "r1", "r2"]);
    let replies = db.stored_replies(&["t".into()]).unwrap();
    assert_eq!(replies[&("c".to_string(), "t".to_string())].count, 1);
}

/// A hook limited to other connections has no cursor in this one.
#[test]
fn pages_follow_the_connections_of_a_hook() {
    let db = seeded(&[("a", 1), ("b", 2), ("c1", 3)]);
    db.restrict_to_connections(&["test-slack".into()]).unwrap();
    let p = page(&db, PageAt::Before("c1"), 1);
    assert_eq!(ids(&p.messages), ["b"]);
    assert!(p.has_older && p.has_newer);
    let db = seeded(&[("a", 1)]);
    db.restrict_to_connections(&["else".into()]).unwrap();
    assert!(db
        .page_messages("c", PageAt::Around("a"), 1, None, None)
        .is_err());
    assert!(db.messages_of_context("c", "t", "a").unwrap().is_empty());
    assert!(db.stored_replies(&["t".into()]).unwrap().is_empty());
}
